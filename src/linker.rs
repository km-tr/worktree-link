use anyhow::{Context, Result};
use colored::Colorize;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Describes what happened when attempting to create a link.
#[derive(Debug, PartialEq)]
pub enum LinkAction {
    Created { source: PathBuf, target: PathBuf },
    Skipped { target: PathBuf, reason: String },
    Overwritten { source: PathBuf, target: PathBuf },
}

/// Describes what happened when attempting to unlink.
#[derive(Debug, PartialEq)]
pub enum UnlinkAction {
    Removed(PathBuf),
    Skipped { target: PathBuf, reason: String },
}

impl std::fmt::Display for LinkAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkAction::Created { source, target } => {
                write!(
                    f,
                    "{} {} -> {}",
                    "LINK".green().bold(),
                    target.display(),
                    source.display()
                )
            }
            LinkAction::Skipped { target, reason } => {
                write!(
                    f,
                    "{} {} ({})",
                    "SKIP".yellow().bold(),
                    target.display(),
                    reason
                )
            }
            LinkAction::Overwritten { source, target } => {
                write!(
                    f,
                    "{} {} -> {}",
                    "OVERWRITE".magenta().bold(),
                    target.display(),
                    source.display()
                )
            }
        }
    }
}

impl std::fmt::Display for UnlinkAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnlinkAction::Removed(path) => {
                write!(f, "{} {}", "UNLINK".red().bold(), path.display())
            }
            UnlinkAction::Skipped { target, reason } => {
                write!(
                    f,
                    "{} {} ({})",
                    "SKIP".yellow().bold(),
                    target.display(),
                    reason
                )
            }
        }
    }
}

/// Create a symlink from `source_path` to `target_path`.
///
/// `source_path` must be an absolute path (under the canonical source root).
/// We intentionally do NOT call `fs::canonicalize` on it so that symlinks
/// within the source tree are preserved as-is, keeping the link/unlink
/// round-trip consistent.
///
/// `target_path` is where the symlink will be created (in the new worktree).
pub fn create_link(
    source_path: &Path,
    target_path: &Path,
    force: bool,
    dry_run: bool,
) -> Result<LinkAction> {
    anyhow::ensure!(
        source_path.is_absolute(),
        "source_path must be absolute: {}",
        source_path.display()
    );

    debug!(
        "create_link: {} -> {}",
        target_path.display(),
        source_path.display()
    );

    if target_path.exists() || target_path.is_symlink() {
        if !force {
            return Ok(LinkAction::Skipped {
                target: target_path.to_path_buf(),
                reason: "already exists (use --force to overwrite)".into(),
            });
        }

        // Guard: if any parent of target_path is a symlink, removing it
        // would delete through the symlink into the real source data.
        if has_symlink_parent(target_path) {
            return Ok(LinkAction::Skipped {
                target: target_path.to_path_buf(),
                reason: "parent directory is a symlink (remove it first)".into(),
            });
        }

        if !dry_run {
            remove_entry(target_path)
                .with_context(|| format!("Failed to remove: {}", target_path.display()))?;
            create_parent_dirs(target_path)?;
            if !symlink(source_path, target_path)? {
                return Ok(already_linked(target_path));
            }
        }

        if dry_run {
            info!("[dry-run] would overwrite: {}", target_path.display());
        } else {
            info!("overwritten: {}", target_path.display());
        }
        return Ok(LinkAction::Overwritten {
            source: source_path.to_path_buf(),
            target: target_path.to_path_buf(),
        });
    }

    // Guard: if any parent of target_path is a symlink, creating a link
    // underneath it would write into the symlink destination instead of
    // the target worktree.
    if has_symlink_parent(target_path) {
        return Ok(LinkAction::Skipped {
            target: target_path.to_path_buf(),
            reason: "parent directory is a symlink (remove it first)".into(),
        });
    }

    if !dry_run {
        create_parent_dirs(target_path)?;
        if !symlink(source_path, target_path)? {
            return Ok(already_linked(target_path));
        }
    }

    if dry_run {
        info!("[dry-run] would link: {}", target_path.display());
    } else {
        info!("linked: {}", target_path.display());
    }
    Ok(LinkAction::Created {
        source: source_path.to_path_buf(),
        target: target_path.to_path_buf(),
    })
}

/// Walk `target_dir` and remove any symlinks that point into `source_dir`.
///
/// This walks the target side (not the source), so it also catches stale
/// symlinks whose source-side originals have been deleted or renamed.
/// Errors on individual entries are logged as warnings and skipped so that
/// the walk continues (best-effort).
pub fn unlink_targets(
    source_dir: &Path,
    target_dir: &Path,
    dry_run: bool,
) -> Result<Vec<UnlinkAction>> {
    // Canonicalize source_dir so the starts_with comparison works correctly
    // against fully-resolved link destinations.
    let canonical_source = fs::canonicalize(source_dir).with_context(|| {
        format!(
            "Failed to canonicalize source dir: {}",
            source_dir.display()
        )
    })?;

    let mut actions = Vec::new();

    walk_symlinks(target_dir, &mut |entry_path| {
        if !entry_path.is_symlink() {
            return Ok(());
        }

        let link_dest = match fs::read_link(&entry_path) {
            Ok(dest) => dest,
            Err(e) => {
                warn!("Skipping {}: {e}", entry_path.display());
                actions.push(UnlinkAction::Skipped {
                    target: entry_path,
                    reason: format!("cannot read symlink: {e}"),
                });
                return Ok(());
            }
        };

        // Resolve relative symlink targets to absolute paths for comparison.
        // fs::read_link can return relative paths, while source_dir is canonical.
        let resolved = if link_dest.is_absolute() {
            link_dest
        } else {
            match entry_path.parent() {
                Some(parent) => parent.join(&link_dest),
                None => link_dest,
            }
        };

        // Normalize and canonicalize for stable prefix checks.
        // For dangling symlinks, fully canonicalizing the destination fails, so
        // we canonicalize the deepest existing ancestor and append the remainder.
        let resolved = canonicalize_with_ancestor_fallback(&resolved);

        // Only remove symlinks that point into the source directory
        if !resolved.starts_with(&canonical_source) {
            return Ok(());
        }

        if !dry_run && let Err(e) = remove_entry(&entry_path) {
            warn!("Failed to remove {}: {e}", entry_path.display());
            actions.push(UnlinkAction::Skipped {
                target: entry_path,
                reason: format!("removal failed: {e}"),
            });
            return Ok(());
        }

        if dry_run {
            info!("[dry-run] would unlink: {}", entry_path.display());
        } else {
            info!("unlinked: {}", entry_path.display());
        }
        actions.push(UnlinkAction::Removed(entry_path));
        Ok(())
    })?;

    actions.sort_by(|a, b| {
        let path_a = match a {
            UnlinkAction::Removed(p) | UnlinkAction::Skipped { target: p, .. } => p,
        };
        let path_b = match b {
            UnlinkAction::Removed(p) | UnlinkAction::Skipped { target: p, .. } => p,
        };
        path_a.cmp(path_b)
    });

    Ok(actions)
}

/// Recursively walk a directory, calling `visitor` on each symlink found.
/// Does not follow symlinks (so symlinked directories are visited but not descended into).
/// Errors on individual entries are warned and skipped (best-effort).
fn walk_symlinks(dir: &Path, visitor: &mut dyn FnMut(PathBuf) -> Result<()>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            warn!("Skipping directory {}: {e}", dir.display());
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("Failed to read dir: {}", dir.display())),
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warn!("Skipping entry: {e}");
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                warn!("Skipping {}: {e}", path.display());
                continue;
            }
        };

        if meta.file_type().is_symlink() {
            visitor(path)?;
        } else if meta.is_dir() {
            // Skip .git to avoid damaging repository internals.
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            walk_symlinks(&path, visitor)?;
        }
    }

    Ok(())
}

/// Normalize a path lexically by resolving `.` and `..` components without
/// touching the filesystem. Useful as a fallback when `fs::canonicalize` fails
/// (e.g. for dangling symlinks).
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                // Never pop past root or prefix components
                match parts.last() {
                    Some(Component::RootDir | Component::Prefix(_)) | None => {}
                    _ => {
                        parts.pop();
                    }
                }
            }
            Component::CurDir => {}
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

/// Canonicalize a path for prefix comparisons.
///
/// If the full path cannot be canonicalized (e.g. dangling symlink target),
/// canonicalize the deepest existing ancestor and append the remaining suffix.
/// This avoids mismatches such as `/var` vs `/private/var` aliases on macOS.
fn canonicalize_with_ancestor_fallback(path: &Path) -> PathBuf {
    let normalized = normalize_lexically(path);
    if let Ok(canonical) = fs::canonicalize(&normalized) {
        return canonical;
    }

    for ancestor in normalized.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }

        let Ok(canonical_ancestor) = fs::canonicalize(ancestor) else {
            continue;
        };
        let Ok(remainder) = normalized.strip_prefix(ancestor) else {
            continue;
        };

        return if remainder.as_os_str().is_empty() {
            canonical_ancestor
        } else {
            canonical_ancestor.join(remainder)
        };
    }

    normalized
}

/// Check if any parent component of `path` is a symlink.
fn has_symlink_parent(path: &Path) -> bool {
    let mut current = path.to_path_buf();
    while let Some(parent) = current.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        if parent.is_symlink() {
            return true;
        }
        current = parent.to_path_buf();
    }
    false
}

fn create_parent_dirs(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent directory: {}", parent.display()))?;
    }
    Ok(())
}

fn remove_entry(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn already_linked(target: &Path) -> LinkAction {
    info!("already linked: {}", target.display());
    LinkAction::Skipped {
        target: target.to_path_buf(),
        reason: "already linked".into(),
    }
}

/// Returns `Ok(false)` when `target` already is a symlink to `source`
#[cfg(unix)]
fn symlink(source: &Path, target: &Path) -> Result<bool> {
    match std::os::unix::fs::symlink(source, target) {
        Ok(()) => Ok(true),
        // Another wtl run (e.g. a concurrent setup hook) can create the same link after our exists() check
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::read_link(target).is_ok_and(|dest| dest == source) =>
        {
            Ok(false)
        }
        Err(e) => Err(e).with_context(|| {
            format!(
                "Failed to create symlink: {} -> {}",
                target.display(),
                source.display()
            )
        }),
    }
}

#[cfg(not(unix))]
fn symlink(source: &Path, target: &Path) -> Result<bool> {
    anyhow::bail!("Symlink creation is only supported on Unix systems")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before UNIX_EPOCH")
            .as_nanos();
        dir.push(format!("worktree-link-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("failed to create test temp dir");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_with_ancestor_fallback_resolves_alias_for_dangling_path() {
        let root = unique_temp_dir();
        let real = root.join("real");
        fs::create_dir_all(&real).expect("failed to create real dir");

        let alias = root.join("alias");
        std::os::unix::fs::symlink(&real, &alias).expect("failed to create alias symlink");

        let dangling = alias.join("missing").join("child");
        let resolved = canonicalize_with_ancestor_fallback(&dangling);
        let canonical_real = fs::canonicalize(&real).expect("failed to canonicalize real dir");
        assert_eq!(resolved, canonical_real.join("missing").join("child"));

        fs::remove_dir_all(&root).expect("failed to cleanup temp dir");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_skips_only_existing_link_to_same_source() {
        let root = unique_temp_dir();
        let source = root.join("source");
        let other = root.join("other");
        fs::write(&source, "").unwrap();
        fs::write(&other, "").unwrap();

        let same = root.join("same");
        std::os::unix::fs::symlink(&source, &same).unwrap();
        assert!(!symlink(&source, &same).unwrap());

        let different = root.join("different");
        std::os::unix::fs::symlink(&other, &different).unwrap();
        assert!(symlink(&source, &different).is_err());

        let file = root.join("file");
        fs::write(&file, "").unwrap();
        assert!(symlink(&source, &file).is_err());

        fs::remove_dir_all(&root).expect("failed to cleanup temp dir");
    }
}

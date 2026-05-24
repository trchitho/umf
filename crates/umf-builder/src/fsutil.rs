//! Small filesystem helpers shared across builder targets.

use std::path::Path;

/// Recursively copy `src` into `dst`, creating `dst` (and any missing
/// parents) as needed.
///
/// Symlinks are recreated as symlinks — their targets are *not* resolved,
/// so a relative link stays relative and a dangling link stays dangling.
/// Regular files are copied byte-for-byte; directories recurse. Shared by
/// the container build's `ADD` handling and the VM staging copy, which
/// previously each carried an identical copy of this routine.
pub(crate) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&src_path)?;
            std::os::unix::fs::symlink(target, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

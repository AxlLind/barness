use std::io::{self, Read};
use std::path::Path;

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use super::ToolError;

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub fn inside<'a>(project: &Path, requested: &'a str) -> &'a Path {
    let path = Path::new(requested);
    path.strip_prefix(project).unwrap_or(path)
}

pub fn read_text(project: &Path, path: &str) -> Result<String, ToolError> {
    read_text_in(&open(project)?, inside(project, path), path)
}

pub fn open(folder: &Path) -> Result<Dir, ToolError> {
    Dir::open_ambient_dir(folder, ambient_authority()).map_err(ToolError::Folder)
}

pub fn read_start(folder: &Dir, file: &Path, max_bytes: u64) -> io::Result<String> {
    if !folder.metadata(file)?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut start = Vec::new();
    folder.open(file)?.take(max_bytes).read_to_end(&mut start)?;
    Ok(String::from_utf8_lossy(&start).into_owned())
}

pub fn read_text_in(folder: &Dir, file: &Path, path: &str) -> Result<String, ToolError> {
    let failed = |source| ToolError::File {
        path: path.into(),
        source,
    };
    let metadata = folder.metadata(file).map_err(failed)?;
    if !metadata.is_file() {
        return Err(ToolError::NotAFile(path.into()));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(ToolError::TooLarge(path.into()));
    }
    String::from_utf8(folder.read(file).map_err(failed)?)
        .map_err(|_| ToolError::Binary(path.into()))
}

#[cfg(test)]
mod tests {
    use crate::tools::tests::{call, edit, fixture};
    use serde_json::json;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn paths_cannot_leave_the_project() {
        let (_root, tools) = fixture();
        let home = tools.project().parent().unwrap().to_owned();
        symlink(&home, tools.project().join("link")).unwrap();
        symlink(home.join("planted"), tools.project().join("dangling")).unwrap();
        for path in ["../secret", "link/secret", "/etc/passwd"] {
            let output = call(&tools, "read", json!({ "path": path, "start_line": 1 })).await;
            assert!(output.content.contains("outside"), "{output:?}");
        }
        for path in ["../planted", "link/planted", "dangling", "link/new/planted"] {
            let output = call(&tools, "edit", edit(path, "", "x")).await;
            assert!(output.is_error, "{path}: {output:?}");
        }
        assert!(!home.join("planted").exists());
        assert!(!home.join("new").exists());
    }
}

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::transcript::{printable, project_name};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const SHORT_COMMIT: usize = 7;

pub struct Place {
    folder: PathBuf,
    pub name: String,
    pub branch: Option<String>,
    checked: Instant,
}

impl Place {
    pub fn new(folder: PathBuf, home: &Path) -> Self {
        Self {
            name: project_name(&folder, home),
            branch: current_branch(&folder),
            folder,
            checked: Instant::now(),
        }
    }

    pub fn refresh(&mut self) -> bool {
        if self.checked.elapsed() < CHECK_INTERVAL {
            return false;
        }
        self.checked = Instant::now();
        let branch = current_branch(&self.folder);
        let is_changed = branch != self.branch;
        self.branch = branch;
        is_changed
    }
}

fn current_branch(folder: &Path) -> Option<String> {
    let git = folder
        .ancestors()
        .map(|folder| folder.join(".git"))
        .find(|git| git.exists())?;
    let git = match git.is_dir() {
        true => git,
        false => {
            let link = fs::read_to_string(&git).ok()?;
            git.parent()?.join(link.strip_prefix("gitdir:")?.trim())
        }
    };
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let name = match head.strip_prefix("ref: ") {
        Some(reference) => reference.trim_start_matches("refs/heads/").into(),
        None => head.chars().take(SHORT_COMMIT).collect::<String>(),
    };
    Some(printable(&name).replace('\n', " "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_is_found_from_inside_a_repository_and_from_a_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let inside = root.join("main/src");
        let linked = root.join("linked");
        let linked_git = root.join("main/.git/worktrees/linked");
        for folder in [&inside, &linked, &linked_git] {
            fs::create_dir_all(folder).unwrap();
        }
        assert_eq!(current_branch(&linked), None);
        let head = root.join("main/.git/HEAD");
        fs::write(&head, "ref: refs/heads/fix/undo\n").unwrap();
        fs::write(linked_git.join("HEAD"), "ref: refs/heads/other\n").unwrap();
        let link = "gitdir: ../main/.git/worktrees/linked\n";
        fs::write(linked.join(".git"), link).unwrap();
        assert_eq!(current_branch(&inside).as_deref(), Some("fix/undo"));
        assert_eq!(current_branch(&linked).as_deref(), Some("other"));
        fs::write(&head, "0123456789abcdef\n").unwrap();
        assert_eq!(current_branch(&inside).as_deref(), Some("0123456"));
    }
}

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};

use crate::tools::files;

const MANIFEST: &str = "SKILL.md";
const SHARED_FOLDER: &str = ".agents/skills";
const PERSONAL_FOLDERS: [&str; 2] = [".config/barness/skills", SHARED_FOLDER];
const BORDER: &str = "---";
const FIELDS: [&str; 3] = ["name", "description", "disable-model-invocation"];
const MAX_FRONTMATTER_BYTES: u64 = 16 * 1024;
const MAX_NAME_CHARACTERS: usize = 64;
const MAX_DESCRIPTION_CHARACTERS: usize = 1024;
const MAX_CATALOG_BYTES: usize = 32 * 1024;
const USAGE: &str = "Skills are instructions for specific kinds of tasks. When a task matches a \
                     description below, read that skill's file before you start and follow it. \
                     Relative paths in a skill start at the folder of its file.";

#[derive(Debug, thiserror::Error)]
enum SkillError {
    #[error(transparent)]
    File(#[from] io::Error),
    #[error("it links to a folder outside the project, which is hidden here")]
    Hidden,
    #[error("it does not start with YAML between two --- lines of at most 16 KB")]
    NoFrontmatter,
    #[error("its YAML is invalid: {0}")]
    Yaml(#[from] serde_saphyr::Error),
    #[error("it has no description")]
    NoDescription,
    #[error("its name must be 1 to 64 letters, digits, and hyphens")]
    Name,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub file: PathBuf,
    pub is_manual: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct FoundSkills {
    pub skills: Vec<Skill>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SkillFinder {
    pub(crate) home: PathBuf,
    pub(crate) project: PathBuf,
    pub(crate) start: PathBuf,
}

#[derive(Deserialize)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    #[serde(default, rename = "disable-model-invocation")]
    is_manual: bool,
}

type Manifest = (PathBuf, Result<String, SkillError>);

impl SkillFinder {
    pub(crate) fn find(&self) -> FoundSkills {
        let mut found = FoundSkills::default();
        for (file, text) in self.in_project().into_iter().chain(self.in_home()) {
            match text.and_then(|text| parse(&file, &text)) {
                Ok(skill) => {
                    if found.skills.iter().all(|other| other.name != skill.name) {
                        found.skills.push(skill);
                    }
                }
                Err(problem) => found
                    .problems
                    .push(format!("skipped the skill {}: {problem}", file.display())),
            }
        }
        let unlisted = found.offered().count() - found.listed().len();
        if unlisted > 0 {
            found.problems.push(format!(
                "the agent is not told about {unlisted} of the skills, because the list is too long"
            ));
        }
        found
    }

    fn in_project(&self) -> Vec<Manifest> {
        let Ok(project) = open(&self.project) else {
            return Vec::new();
        };
        let mut manifests = Vec::new();
        for folder in self.start.ancestors() {
            let Ok(inside) = folder.strip_prefix(&self.project) else {
                break;
            };
            let inside = inside.join(SHARED_FOLDER);
            let folder = folder.join(SHARED_FOLDER);
            let Ok(entries) = project.read_dir(&inside) else {
                continue;
            };
            let names = entries.filter_map(|entry| Some(entry.ok()?.file_name()));
            for name in visible(names) {
                let entry = inside.join(&name);
                let manifest = entry.join(MANIFEST);
                let text = match project.metadata(&entry) {
                    Ok(entry) if !entry.is_dir() => continue,
                    Ok(_) if is_missing(&project, &manifest) => continue,
                    Ok(_) => files::read_start(&project, &manifest, MAX_FRONTMATTER_BYTES),
                    Err(error) => Err(error),
                };
                let file = folder.join(name).join(MANIFEST);
                manifests.push((file, text.map_err(SkillError::from)));
            }
        }
        manifests
    }

    fn in_home(&self) -> impl Iterator<Item = Manifest> {
        personal_skills(&self.home).map(|(folder, skill)| {
            let is_hidden = folder.starts_with(&self.project)
                && folder
                    .canonicalize()
                    .is_ok_and(|target| !target.starts_with(&self.project));
            let text = match skill {
                _ if is_hidden => Err(SkillError::Hidden),
                Ok(skill) => {
                    let manifest = Path::new(MANIFEST);
                    files::read_start(&skill, manifest, MAX_FRONTMATTER_BYTES)
                        .map_err(SkillError::from)
                }
                Err(error) => Err(error.into()),
            };
            (folder.join(MANIFEST), text)
        })
    }
}

impl FoundSkills {
    fn offered(&self) -> impl Iterator<Item = &Skill> {
        self.skills.iter().filter(|skill| !skill.is_manual)
    }

    fn listed(&self) -> Vec<String> {
        let mut free = MAX_CATALOG_BYTES;
        self.offered()
            .map(|skill| {
                let file = skill.file.display();
                format!("- {} ({file}): {}", skill.name, skill.description)
            })
            .take_while(|line| {
                let fits = line.len() <= free;
                free = free.saturating_sub(line.len());
                fits
            })
            .collect()
    }

    pub(crate) fn catalog(&self) -> Option<String> {
        let listed = self.listed();
        (!listed.is_empty()).then(|| {
            let listed = listed.join("\n");
            format!("<available_skills>\n{USAGE}\n\n{listed}\n</available_skills>")
        })
    }
}

pub(crate) fn personal_skills(home: &Path) -> impl Iterator<Item = (PathBuf, io::Result<Dir>)> {
    PERSONAL_FOLDERS
        .map(|folder| home.join(folder))
        .into_iter()
        .flat_map(|folder| {
            let entries = fs::read_dir(&folder).into_iter().flatten();
            let names = entries.filter_map(|entry| Some(entry.ok()?.file_name()));
            visible(names)
                .into_iter()
                .map(move |name| folder.join(name))
        })
        .filter_map(|folder| {
            let skill = open_skill(&folder).transpose()?;
            Some((folder, skill))
        })
}

pub(crate) fn personal_skill_around(home: &Path, path: &Path) -> Option<(Dir, PathBuf)> {
    PERSONAL_FOLDERS.iter().find_map(|skills| {
        let skills = home.join(skills);
        let mut inside = path.strip_prefix(&skills).ok()?.components();
        let Component::Normal(name) = inside.next()? else {
            return None;
        };
        let skill = open_skill(&skills.join(name)).ok()??;
        Some((skill, inside.as_path().into()))
    })
}

fn open_skill(folder: &Path) -> io::Result<Option<Dir>> {
    let skill = match open(folder) {
        Ok(skill) => skill,
        Err(error) if error.kind() == ErrorKind::NotADirectory => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((!is_missing(&skill, Path::new(MANIFEST))).then_some(skill))
}

fn open(folder: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(folder, ambient_authority())
}

fn is_missing(folder: &Dir, file: &Path) -> bool {
    folder
        .symlink_metadata(file)
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

fn visible(names: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let mut names: Vec<OsString> = names
        .filter(|name| !name.as_encoded_bytes().starts_with(b"."))
        .collect();
    names.sort();
    names
}

fn parse(file: &Path, text: &str) -> Result<Skill, SkillError> {
    let lines: Vec<&str> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim_end)
        .collect();
    let [BORDER, rest @ ..] = lines.as_slice() else {
        return Err(SkillError::NoFrontmatter);
    };
    let end = rest.iter().position(|&line| line == BORDER);
    let yaml = &rest[..end.ok_or(SkillError::NoFrontmatter)?];
    let Frontmatter {
        name,
        description,
        is_manual,
    } = serde_saphyr::from_str(&yaml.join("\n"))
        .or_else(|problem| serde_saphyr::from_str(&repaired(yaml)).map_err(|_| problem))?;

    let description: String = description
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_DESCRIPTION_CHARACTERS)
        .collect();
    if description.is_empty() {
        return Err(SkillError::NoDescription);
    }
    let folder = file.parent().and_then(Path::file_name).unwrap_or_default();
    let name = name.unwrap_or_else(|| folder.display().to_string());
    let is_allowed = |character: char| character.is_alphanumeric() || "-_.:".contains(character);
    if !(1..=MAX_NAME_CHARACTERS).contains(&name.chars().count()) || !name.chars().all(is_allowed) {
        return Err(SkillError::Name);
    }
    Ok(Skill {
        name,
        description,
        file: file.into(),
        is_manual,
    })
}

fn repaired(yaml: &[&str]) -> String {
    let mut is_known = false;
    let mut repaired = String::new();
    for line in yaml {
        let is_continued = line.is_empty() || line.starts_with([' ', '\t']);
        let field = line.split_once(':').filter(|_| !is_continued);
        if !is_continued {
            is_known = field.is_some_and(|(key, _)| FIELDS.contains(&key));
        }
        if !is_known {
            continue;
        }
        match field.map(|(key, value)| (key, value.trim())) {
            Some((key @ ("name" | "description"), value))
                if !value.is_empty() && !value.starts_with(['"', '\'', '|', '>']) =>
            {
                repaired.push_str(&format!("{key}: '{}'", value.replace('\'', "''")));
            }
            _ => repaired.push_str(line),
        }
        repaired.push('\n');
    }
    repaired
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fixture() -> (tempfile::TempDir, SkillFinder) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let project = home.join("project");
        let start = project.join("src");
        fs::create_dir_all(&start).unwrap();
        let finder = SkillFinder {
            home,
            project,
            start,
        };
        (root, finder)
    }

    fn add(folder: &Path, name: &str, description: &str) {
        let folder = folder.join(name);
        fs::create_dir_all(&folder).unwrap();
        let text = format!("---\nname: {name}\ndescription: {description}\n---\nbody");
        fs::write(folder.join(MANIFEST), text).unwrap();
    }

    #[test]
    fn closer_and_more_specific_skills_win() {
        let (_root, finder) = fixture();
        let folders = [
            finder.start.join(SHARED_FOLDER),
            finder.project.join(SHARED_FOLDER),
            finder.home.join(PERSONAL_FOLDERS[0]),
            finder.home.join(PERSONAL_FOLDERS[1]),
        ];
        for (index, folder) in folders.iter().enumerate() {
            for name in &["a", "b", "c", "d"][index..] {
                add(folder, name, &format!("from {index}"));
            }
        }
        let found = finder.find();
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        let names = found.skills.iter().map(|skill| skill.name.as_str());
        assert_eq!(names.collect::<Vec<_>>(), ["a", "b", "c", "d"]);
        assert!(
            found
                .skills
                .iter()
                .all(|skill| skill.description == "from 0")
        );

        fs::remove_dir_all(&folders[0]).unwrap();
        let found = finder.find();
        let files: Vec<&Path> = found.skills.iter().map(|skill| &*skill.file).collect();
        assert_eq!(files[0], folders[1].join("b/SKILL.md"));
        fs::remove_dir_all(&folders[1]).unwrap();
        assert_eq!(finder.find().skills[0].description, "from 2");
    }

    #[test]
    fn project_skills_cannot_show_files_from_outside() {
        let (_root, finder) = fixture();
        add(&finder.home.join("private"), "secret", "hidden");
        let skills = finder.project.join(SHARED_FOLDER);
        fs::create_dir_all(skills.join("file")).unwrap();
        let secret = finder.home.join("private/secret");
        symlink(&secret, skills.join("folder")).unwrap();
        symlink(secret.join(MANIFEST), skills.join("file/SKILL.md")).unwrap();
        let found = finder.find();
        assert!(found.skills.is_empty(), "{:?}", found.skills);
        assert_eq!(found.problems.len(), 2);
    }

    #[test]
    fn linked_personal_skills_are_found_where_they_are_linked() {
        let (_root, finder) = fixture();
        add(&finder.home.join("elsewhere"), "pdf", "reads PDFs");
        let skills = finder.home.join(SHARED_FOLDER);
        fs::create_dir_all(&skills).unwrap();
        symlink(finder.home.join("elsewhere/pdf"), skills.join("pdf")).unwrap();
        let found = finder.find();
        assert_eq!(found.skills[0].file, skills.join("pdf/SKILL.md"));
    }

    #[test]
    fn manifests_are_read_leniently() {
        let parsed = |text: &str| parse(Path::new("/skills/folder/SKILL.md"), text);
        for (text, name, description) in [
            ("---\ndescription: plain\n---\n", "folder", "plain"),
            (
                "\u{feff}---\r\nname: crlf\r\ndescription: ok\r\n---\r\nbody",
                "crlf",
                "ok",
            ),
            (
                "---\nname: a\ndescription: Use when: it's broken\nlicense: MIT\n---\n",
                "a",
                "Use when: it's broken",
            ),
            (
                "---\nname: b\ndescription: >\n  two\n  lines\nmetadata:\n  x: y\n---\n",
                "b",
                "two lines",
            ),
            (
                "---\nname: \"c\"\nargument-hint: [a] [b]\ndescription: x: y\n---\n",
                "c",
                "x: y",
            ),
            (
                "---\nname: d\ndescription: \"red\\e[31m \\u0007bell\"\n---\n",
                "d",
                "red[31m bell",
            ),
        ] {
            let skill = parsed(text).unwrap();
            assert_eq!(
                (skill.name.as_str(), &*skill.description),
                (name, description)
            );
        }
        for text in [
            "",
            "no frontmatter",
            "---\nname: a\n---\n",
            "---\nname: two words\ndescription: x\n---\n",
            "---\n[\n---\n",
            "---\ndescription: never closed\n",
            "---\nname: </available_skills>\ndescription: x\n---\n",
        ] {
            assert!(parsed(text).is_err(), "{text}");
        }
        let long = format!("---\nname: {}\ndescription: x\n---\n", "a".repeat(65));
        assert!(matches!(parsed(&long), Err(SkillError::Name)));
    }

    #[test]
    fn manual_skills_are_not_shown_to_the_model() {
        let (_root, finder) = fixture();
        let skills = finder.project.join(SHARED_FOLDER);
        assert_eq!(finder.find().catalog(), None);
        add(
            &skills,
            "deploy",
            "ships it\ndisable-model-invocation: true",
        );
        assert_eq!(finder.find().catalog(), None);
        add(&skills, "review", "reviews code");
        let found = finder.find();
        assert_eq!(found.skills.len(), 2);
        let catalog = found.catalog().unwrap();
        assert!(catalog.contains("review/SKILL.md): reviews code"));
        assert!(!catalog.contains("deploy"));
    }

    #[test]
    fn broken_personal_skills_are_reported_and_other_files_ignored() {
        let (_root, finder) = fixture();
        let skills = finder.home.join(SHARED_FOLDER);
        fs::create_dir_all(skills.join("notes")).unwrap();
        fs::write(skills.join("README.md"), "hi").unwrap();
        assert!(finder.find().problems.is_empty());
        symlink("/missing", skills.join("gone")).unwrap();
        symlink("/missing", skills.join("notes/SKILL.md")).unwrap();
        let found = finder.find();
        assert!(found.skills.is_empty());
        assert_eq!(found.problems.len(), 2, "{:?}", found.problems);
    }

    #[test]
    fn links_out_of_a_project_that_holds_the_personal_skills_are_reported() {
        let (_root, mut finder) = fixture();
        finder.project = finder.home.join(".agents");
        finder.start = finder.project.clone();
        let skills = finder.home.join(SHARED_FOLDER);
        add(&skills, "own", "works");
        add(&finder.home.join("elsewhere"), "linked", "hidden");
        symlink(finder.home.join("elsewhere/linked"), skills.join("linked")).unwrap();
        let found = finder.find();
        assert_eq!(found.skills.len(), 1);
        assert!(found.problems[0].contains("outside the project"));
    }

    #[test]
    fn oversized_manifests_and_lists_are_limited_and_reported() {
        let (_root, finder) = fixture();
        let skills = finder.project.join(SHARED_FOLDER);
        add(&skills, "huge", &"x".repeat(20_000));
        assert!(finder.find().problems[0].contains("16 KB"));
        for number in 0..60 {
            add(&skills, &format!("skill{number}"), &"x".repeat(1000));
        }
        let found = finder.find();
        assert_eq!(found.skills.len(), 60);
        assert!(found.problems[1].contains("too long"));
        assert!(found.catalog().unwrap().len() < MAX_CATALOG_BYTES + 1000);
    }
}

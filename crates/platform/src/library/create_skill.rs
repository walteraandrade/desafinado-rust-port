use desafinado_core::log_err::LogErr;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

pub use desafinado_features::skills::library::CreateSkillResult;
use desafinado_features::skills::skill_frontmatter::check_skill_name;
pub use desafinado_features::skills::skill_template::{TEMPLATE_DESCRIPTION, skill_template};

use super::handlers::{LibraryDeps, is_listed_root};
use super::roots::{claude_root, shared_root};
use super::scan::SKILL_FILE_NAME;
use crate::files::{parse_path_request, write_atomic_unconditionally};
use crate::fs_failure::describe_failure;

const MAX_NAME_CHARS: usize = 200;

fn failed(reason: impl Into<String>) -> CreateSkillResult {
    CreateSkillResult::Failed {
        reason: reason.into(),
    }
}

fn make_folder(folder: &Path, name: &str) -> Option<CreateSkillResult> {
    match fs::create_dir(folder) {
        Ok(()) => None,
        Err(error) => Some(failed(match error.kind() {
            io::ErrorKind::AlreadyExists => {
                format!("A folder named \"{name}\" already exists there")
            }
            io::ErrorKind::NotFound => "Folder not found".to_owned(),
            _ => describe_failure(&error).to_owned(),
        })),
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn could_not_link(folder: &Path, error: &io::Error) -> String {
    log::warn!("linking {} for Claude Code: {error}", folder.display());
    format!(
        "Could not link it for Claude Code: {}",
        describe_failure(error)
    )
}

fn link_for_claude(home: &str, folder: &Path, name: &str) -> Option<String> {
    let claude = PathBuf::from(claude_root(home));
    let shared = PathBuf::from(shared_root(home));
    if same_folder(&claude, &shared) {
        return None;
    }
    if let Err(error) = fs::create_dir_all(&claude) {
        return Some(could_not_link(folder, &error));
    }
    let link = claude.join(name);
    match symlink(folder, &link) {
        Ok(()) => None,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read_link(&link).is_ok_and(|target| target == folder) {
                return None;
            }
            Some(format!(
                "Claude Code already has a skill named \"{name}\", so this one was not linked there"
            ))
        }
        Err(error) => Some(could_not_link(folder, &error)),
    }
}

pub fn create_skill(deps: &LibraryDeps, root: &str, name: &str) -> CreateSkillResult {
    let Some(root) = parse_path_request(root) else {
        return failed("Invalid request");
    };
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.contains('\0') {
        return failed("Invalid request");
    }
    let name = name.trim();
    if let Some(problem) = check_skill_name(name, None).first() {
        return failed(problem.message.clone());
    }
    match is_listed_root(deps, &root) {
        None => return failed(format!("Could not read {}", super::roots::ROOTS_FILE_NAME)),
        Some(false) => return failed("Not a Library folder"),
        Some(true) => {}
    }
    let shared = root == shared_root(deps.home);
    if shared && let Err(error) = fs::create_dir_all(&root) {
        return failed(describe_failure(&error));
    }
    let folder = Path::new(&root).join(name);
    if let Some(refused) = make_folder(&folder, name) {
        return refused;
    }
    let file = folder.join(SKILL_FILE_NAME);
    let text = match skill_template(name) {
        Ok(text) => text,
        Err(problem) => {
            fs::remove_dir(&folder).log_warn();
            return failed(problem.message);
        }
    };
    if let Err(error) = write_atomic_unconditionally(&file, &text) {
        fs::remove_dir(&folder).log_warn();
        return failed(describe_failure(&error));
    }
    let note = if shared {
        link_for_claude(deps.home, &folder, name)
    } else {
        None
    };
    CreateSkillResult::Created {
        path: fs::canonicalize(&file)
            .unwrap_or(file)
            .to_string_lossy()
            .into_owned(),
        name: name.to_owned(),
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{RealFileSystem, RootsStore};
    use desafinado_features::skills::frontmatter_fields::{FrontmatterReading, read_frontmatter};

    struct Env {
        _dir: tempfile::TempDir,
        base: std::path::PathBuf,
        home: String,
        store: RootsStore,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let home = base.join("home");
        fs::create_dir_all(home.join(".claude/skills")).unwrap();
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        fs::create_dir_all(base.join("data")).unwrap();
        Env {
            store: RootsStore::new(&base.join("data")),
            home: home.to_string_lossy().into_owned(),
            base,
            _dir: dir,
        }
    }

    impl Env {
        fn deps(&self) -> LibraryDeps<'_> {
            LibraryDeps {
                home: &self.home,
                store: &self.store,
                file_system: &RealFileSystem,
            }
        }
        fn claude(&self) -> String {
            format!("{}/.claude/skills", self.home)
        }
        fn agents(&self) -> String {
            format!("{}/.agents/skills", self.home)
        }
    }

    #[test]
    fn a_skill_for_all_agents_is_linked_where_claude_code_reads_skills() {
        let e = env();
        let result = create_skill(&e.deps(), &e.agents(), "shared-one");
        assert!(matches!(
            result,
            CreateSkillResult::Created { note: None, .. }
        ));
        let link = Path::new(&e.claude()).join("shared-one");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new(&e.agents()).join("shared-one")
        );
        assert!(link.join("SKILL.md").is_file());
    }

    #[test]
    fn creates_the_shared_and_claude_folders_when_they_do_not_exist_yet() {
        let e = env();
        fs::remove_dir(e.claude()).unwrap();
        fs::remove_dir(e.agents()).unwrap();
        let result = create_skill(&e.deps(), &e.agents(), "first");
        assert!(matches!(
            result,
            CreateSkillResult::Created { note: None, .. }
        ));
        assert!(Path::new(&e.agents()).join("first/SKILL.md").is_file());
        assert!(Path::new(&e.claude()).join("first/SKILL.md").is_file());
    }

    #[test]
    fn keeps_a_claude_code_skill_with_the_same_name_and_says_so() {
        let e = env();
        fs::create_dir(format!("{}/taken", e.claude())).unwrap();
        let CreateSkillResult::Created { note, .. } = create_skill(&e.deps(), &e.agents(), "taken")
        else {
            panic!("not created")
        };
        assert_eq!(
            note.as_deref(),
            Some(
                "Claude Code already has a skill named \"taken\", so this one was not linked there"
            )
        );
        assert!(
            fs::symlink_metadata(format!("{}/taken", e.claude()))
                .unwrap()
                .is_dir()
        );
    }

    #[test]
    fn links_nothing_when_claude_code_already_reads_the_shared_folder() {
        let e = env();
        fs::remove_dir(e.claude()).unwrap();
        symlink(e.agents(), e.claude()).unwrap();
        let result = create_skill(&e.deps(), &e.agents(), "one-folder");
        assert!(matches!(
            result,
            CreateSkillResult::Created { note: None, .. }
        ));
        assert!(
            fs::symlink_metadata(format!("{}/one-folder", e.agents()))
                .unwrap()
                .is_dir()
        );
    }

    #[test]
    fn a_skill_in_another_folder_is_not_linked() {
        let e = env();
        let result = create_skill(&e.deps(), &e.claude(), "only-claude");
        assert!(matches!(
            result,
            CreateSkillResult::Created { note: None, .. }
        ));
        let made = fs::symlink_metadata(format!("{}/only-claude", e.claude())).unwrap();
        assert!(made.is_dir());
        assert!(!Path::new(&e.agents()).join("only-claude").exists());
    }

    #[test]
    fn reuses_a_link_left_behind_by_an_earlier_skill_with_the_same_name() {
        let e = env();
        let target = Path::new(&e.agents()).join("again");
        symlink(&target, format!("{}/again", e.claude())).unwrap();
        let result = create_skill(&e.deps(), &e.agents(), "again");
        assert!(matches!(
            result,
            CreateSkillResult::Created { note: None, .. }
        ));
        assert!(Path::new(&e.claude()).join("again/SKILL.md").is_file());
    }

    #[test]
    fn still_creates_the_skill_and_says_why_when_claude_code_folder_cannot_be_made() {
        let e = env();
        fs::remove_dir(e.claude()).unwrap();
        fs::write(e.claude(), "not a folder").unwrap();
        let CreateSkillResult::Created { note, .. } =
            create_skill(&e.deps(), &e.agents(), "blocked")
        else {
            panic!("not created")
        };
        assert!(
            note.unwrap()
                .starts_with("Could not link it for Claude Code: ")
        );
        assert!(Path::new(&e.agents()).join("blocked/SKILL.md").is_file());
    }

    #[test]
    fn creates_root_name_skill_md_from_the_template() {
        let e = env();
        let result = create_skill(&e.deps(), &e.claude(), "pdf-processing");
        let path = format!("{}/pdf-processing/SKILL.md", e.claude());
        assert_eq!(
            result,
            CreateSkillResult::Created {
                path: path.clone(),
                name: "pdf-processing".into(),
                note: None,
            }
        );
        let text = fs::read_to_string(path).unwrap();
        assert!(
            text.starts_with(
                "---\nname: pdf-processing\ndescription: Describe what this skill does"
            )
        );
        assert!(text.contains("\n# Pdf processing\n"));
        assert!(text.ends_with("what to do in each.\n"));
    }

    #[test]
    fn writes_a_skill_md_whose_frontmatter_reads_back_and_passes_the_name_check() {
        let e = env();
        create_skill(&e.deps(), &e.claude(), "123");
        let text = fs::read_to_string(format!("{}/123/SKILL.md", e.claude())).unwrap();
        let FrontmatterReading::Present(fields) = read_frontmatter(&text) else {
            panic!("no frontmatter")
        };
        assert_eq!(fields.get("name").and_then(|v| v.as_str()), Some("123"));
        assert!(check_skill_name("123", None).is_empty());
    }

    #[test]
    fn creates_in_the_second_default_root_a_project_root_and_with_the_trimmed_name() {
        let e = env();
        let project = e.base.join("repo/skills");
        fs::create_dir_all(&project).unwrap();
        let project = project.to_string_lossy().into_owned();
        e.store.save(std::slice::from_ref(&project)).unwrap();
        assert!(matches!(
            create_skill(&e.deps(), &project, "  trimmed  "),
            CreateSkillResult::Created { name, .. } if name == "trimmed"
        ));
        assert!(Path::new(&project).join("trimmed/SKILL.md").is_file());
        let agents = format!("{}/.agents/skills", e.home);
        assert!(matches!(
            create_skill(&e.deps(), &agents, "organização"),
            CreateSkillResult::Created { .. }
        ));
    }

    #[test]
    fn refuses_a_name_that_breaks_a_rule_with_its_message() {
        let e = env();
        assert_eq!(
            create_skill(&e.deps(), &e.claude(), "Pdf"),
            failed("name must be lowercase")
        );
        assert!(matches!(
            create_skill(&e.deps(), &e.claude(), "a b"),
            CreateSkillResult::Failed { .. }
        ));
        assert_eq!(
            create_skill(&e.deps(), &e.claude(), ""),
            failed("Invalid request")
        );
    }

    #[test]
    fn refuses_a_name_that_is_taken_by_a_folder_a_file_or_a_broken_link() {
        let e = env();
        let claude = e.claude();
        fs::create_dir(format!("{claude}/dir")).unwrap();
        fs::write(format!("{claude}/file"), "x").unwrap();
        symlink("/nowhere", format!("{claude}/link")).unwrap();
        for name in ["dir", "file", "link"] {
            assert_eq!(
                create_skill(&e.deps(), &claude, name),
                failed(format!("A folder named \"{name}\" already exists there"))
            );
        }
        assert!(matches!(
            create_skill(&e.deps(), &claude, "free"),
            CreateSkillResult::Created { .. }
        ));
    }

    #[test]
    fn creates_once_when_requests_race_for_the_same_name() {
        let e = env();
        let results: Vec<CreateSkillResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..3)
                .map(|_| scope.spawn(|| create_skill(&e.deps(), &e.claude(), "race")))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let created = results
            .iter()
            .filter(|r| matches!(r, CreateSkillResult::Created { .. }))
            .count();
        assert_eq!(created, 1);
    }

    #[test]
    fn refuses_a_folder_that_is_not_a_listed_root() {
        let e = env();
        let other = e.base.join("other");
        fs::create_dir_all(&other).unwrap();
        for root in [
            other.to_string_lossy().into_owned(),
            e.home.clone(),
            format!("{}/inside", e.claude()),
            format!("{}/", e.claude()),
            format!("{}/.", e.claude()),
        ] {
            assert_eq!(
                create_skill(&e.deps(), &root, "x"),
                failed("Not a Library folder"),
                "{root}"
            );
        }
    }

    #[test]
    fn refuses_a_project_root_that_was_removed_and_unreadable_root_lists() {
        let e = env();
        let project = e.base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let project = project.to_string_lossy().into_owned();
        e.store.save(std::slice::from_ref(&project)).unwrap();
        e.store.save(&[]).unwrap();
        assert_eq!(
            create_skill(&e.deps(), &project, "x"),
            failed("Not a Library folder")
        );
        fs::write(e.base.join("data/library-roots.json"), "{bad").unwrap();
        assert_eq!(
            create_skill(&e.deps(), &e.claude(), "x"),
            failed("Could not read library-roots.json")
        );
    }

    #[test]
    fn answers_with_the_real_path_when_the_root_is_a_link() {
        let e = env();
        let real = e.base.join("real-skills");
        fs::create_dir_all(&real).unwrap();
        let link = format!("{}/proj", e.home);
        symlink(&real, &link).unwrap();
        e.store.save(std::slice::from_ref(&link)).unwrap();
        let CreateSkillResult::Created { path, .. } = create_skill(&e.deps(), &link, "linked")
        else {
            panic!("not created")
        };
        assert_eq!(path, real.join("linked/SKILL.md").to_string_lossy());
    }
}

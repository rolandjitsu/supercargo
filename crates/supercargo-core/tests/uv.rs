//! End-to-end planning tests against the uv fixture workspace
//! (tests/fixtures/uv-demo at the repo root): copy it into a fresh git repo,
//! commit, mutate, and check what the planner decides.

use std::path::Path;
use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use supercargo_core::Error as CoreError;
use supercargo_core::inputs;
use supercargo_core::plan::{BuildPlan, Decision};
use supercargo_core::registry::NeverExists;
use supercargo_core::strategy::{self, PlanOptions, Strategy};
use supercargo_core::vcs::GitCli;
use supercargo_core::workspace::{Closure, Workspace};

#[test]
fn discovers_images_and_closures() {
    let repo = UvRepo::new();
    let ws = repo.workspace();

    let names: Vec<String> = ws.images().unwrap().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["beta", "svc-alpha"]);
    assert_eq!(ws.image_table(), "[tool.supercargo]");
    assert_eq!(ws.member_noun(), "package");

    let alpha = closure(&ws, "svc-alpha");
    assert_eq!(members(&alpha), ["common", "svc-alpha"], "groups excluded");
    assert_eq!(
        externals(&alpha),
        ["idna", "six", "typing-extensions"],
        "edge extras and marked deps count; groups do not"
    );

    let beta = closure(&ws, "beta");
    assert_eq!(members(&beta), ["common", "svc-beta"]);
    assert_eq!(
        externals(&beta),
        ["six"],
        "beta does not request common[fast]"
    );
}

#[test]
fn hash_is_deterministic_across_clones() {
    let first = UvRepo::new().hash_plan();
    let second = UvRepo::new().hash_plan();
    assert_eq!(first.targets[0].image, "registry.example.com/demo/beta");
    for (a, b) in first.targets.iter().zip(&second.targets) {
        assert!(a.input_hash.starts_with("h1-"));
        assert_eq!(a.input_hash, b.input_hash, "{} differs", a.name);
    }
}

#[test]
fn member_change_rebuilds_only_dependents() {
    let repo = UvRepo::new();
    let base = repo.head();
    repo.append("packages/svc-beta/src/svc_beta/__init__.py", "# touched\n");
    repo.commit("feat: touch beta");

    let plan = repo.diff_plan(&base);
    assert_eq!(decisions(&plan), [("beta", true), ("svc-alpha", false)]);
    assert_eq!(
        plan.targets[0].reasons,
        ["package svc-beta changed: packages/svc-beta/src/svc_beta/__init__.py"]
    );
}

#[test]
fn shared_member_change_rebuilds_both() {
    let repo = UvRepo::new();
    let base = repo.head();
    repo.append("packages/common/src/common/__init__.py", "# touched\n");
    repo.commit("feat: touch common");
    assert_eq!(
        decisions(&repo.diff_plan(&base)),
        [("beta", true), ("svc-alpha", true)]
    );
}

#[test]
fn group_only_and_excluded_changes_rebuild_nothing() {
    let repo = UvRepo::new();
    let base = repo.head();
    repo.append(
        "packages/dev-helper/src/dev_helper/__init__.py",
        "# touched\n",
    );
    repo.append("packages/svc-alpha/tests/test_alpha.py", "# touched\n");
    repo.commit("test: touch dev-only files");
    assert_eq!(
        decisions(&repo.diff_plan(&base)),
        [("beta", false), ("svc-alpha", false)]
    );
}

#[test]
fn lock_bump_rebuilds_only_images_pinning_the_package() {
    let repo = UvRepo::new();
    let base = repo.head();
    repo.replace(
        "uv.lock",
        "name = \"idna\"\nversion = \"3.7\"",
        "name = \"idna\"\nversion = \"3.8\"",
    );
    repo.commit("build: bump idna");

    let plan = repo.diff_plan(&base);
    assert_eq!(decisions(&plan), [("beta", false), ("svc-alpha", true)]);
    assert_eq!(
        plan.targets[1].reasons,
        ["dependency idna changed in uv.lock"]
    );
}

#[test]
fn global_settings_rebuild_everything() {
    for (path, from, to) in [
        (
            "uv.lock",
            "requires-python = \">=3.11\"",
            "requires-python = \">=3.12\"",
        ),
        ("pyproject.toml", "line-length = 100", "line-length = 88"),
    ] {
        let repo = UvRepo::new();
        let base = repo.head();
        repo.replace(path, from, to);
        repo.commit("build: change a global setting");
        let plan = repo.diff_plan(&base);
        assert_eq!(decisions(&plan), [("beta", true), ("svc-alpha", true)]);
        assert!(
            plan.targets[0].reasons[0].starts_with(&format!("root {path} changed")),
            "{:?}",
            plan.targets[0].reasons
        );
    }
}

#[test]
fn supercargo_config_and_member_lists_are_not_global() {
    let repo = UvRepo::new();
    let base = repo.head();
    let before = repo.hash_plan();
    repo.replace(
        "pyproject.toml",
        "tag_with = [\"hash\", \"git-sha\"]",
        "tag_with = [\"hash\"]",
    );
    repo.replace(
        "pyproject.toml",
        "members = [\"packages/*\"]",
        "members = [\"packages/*\", \"libs/*\"]",
    );
    repo.commit("chore: change plan-only settings");
    assert_eq!(
        decisions(&repo.diff_plan(&base)),
        [("beta", false), ("svc-alpha", false)]
    );
    assert_eq!(
        repo.hash_plan().targets[0].input_hash,
        before.targets[0].input_hash
    );
}

#[test]
fn groups_opt_into_the_closure_and_the_hash() {
    let repo = UvRepo::new();
    let before = repo.hash_plan();
    repo.replace(
        "packages/svc-alpha/pyproject.toml",
        "exclude_paths = [\"tests\"]",
        "exclude_paths = [\"tests\"]\ngroups = [\"Test\", \"dev\"]",
    );
    repo.commit("feat: ship the test and dev groups");

    let ws = repo.workspace();
    let alpha = closure(&ws, "svc-alpha");
    assert_eq!(members(&alpha), ["common", "dev-helper", "svc-alpha"]);
    assert!(alpha.external_packages.contains_key("colorama"));
    assert!(alpha.external_packages.contains_key("iniconfig"));
    assert_ne!(
        repo.hash_plan().targets[1].input_hash,
        before.targets[1].input_hash
    );

    let base = repo.head();
    repo.append(
        "packages/dev-helper/src/dev_helper/__init__.py",
        "# touched\n",
    );
    repo.commit("feat: touch dev-helper");
    assert_eq!(
        decisions(&repo.diff_plan(&base)),
        [("beta", false), ("svc-alpha", true)]
    );
}

#[test]
fn unknown_groups_are_config_errors() {
    let repo = UvRepo::new();
    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "image = \"beta\"",
        "image = \"beta\"\ngroups = [\"dev\"]",
    );
    assert_config_error(&repo, "groups entry dev is not a dependency group");
}

#[test]
fn extra_packages_alias_unions_closures() {
    let repo = UvRepo::new();
    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "image = \"beta\"",
        "image = \"beta\"\nextra_packages = [\"Svc_Alpha\"]",
    );
    let ws = repo.workspace();
    let beta = closure(&ws, "beta");
    assert_eq!(members(&beta), ["common", "svc-alpha", "svc-beta"]);
    assert!(beta.external_packages.contains_key("idna"));

    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "\"Svc_Alpha\"",
        "\"nope\"",
    );
    assert_config_error(&repo, "extra_crates entry nope is not a workspace member");
}

#[test]
fn bin_must_name_a_script() {
    let repo = UvRepo::new();
    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "image = \"beta\"",
        "image = \"beta\"\nbin = \"svc-beta\"",
    );
    assert_eq!(
        repo.workspace()
            .image("beta")
            .unwrap()
            .config
            .bin
            .as_deref(),
        Some("svc-beta")
    );
    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "bin = \"svc-beta\"",
        "bin = \"nope\"",
    );
    assert_config_error(&repo, "bin nope is not a [project.scripts] entry");
}

#[test]
fn a_package_with_several_images_is_ambiguous_by_name() {
    let repo = UvRepo::new();
    repo.replace(
        "packages/svc-beta/pyproject.toml",
        "[tool.supercargo]\nimage = \"beta\"\nextra_paths = [\"configs/beta.yaml\"]\n\n[tool.supercargo.build_args]\nPROFILE = \"release\"\n",
        "[[tool.supercargo.images]]\nimage = \"beta\"\n\n[[tool.supercargo.images]]\nimage = \"beta-debug\"\n",
    );
    let err = repo.workspace().image("svc-beta").unwrap_err();
    assert_eq!(
        err.to_string(),
        "package svc-beta packages several images (beta, beta-debug); pass an image name instead"
    );
}

#[test]
fn packages_without_scripts_can_be_images() {
    let repo = UvRepo::new();
    repo.append("packages/common/pyproject.toml", "\n[tool.supercargo]\n");
    repo.write("packages/common/Dockerfile", "FROM scratch\n");
    let names: Vec<String> = repo
        .workspace()
        .images()
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["beta", "common", "svc-alpha"]);
}

#[test]
fn a_closure_reaching_the_root_project_is_an_error() {
    let repo = UvRepo::new();
    repo.replace(
        "uv.lock",
        "source = { editable = \"packages/svc-beta\" }\ndependencies = [",
        "source = { editable = \"packages/svc-beta\" }\ndependencies = [\n    { name = \"demo\" },",
    );
    let ws = repo.workspace();
    let err = ws.closure(&ws.image("beta").unwrap()).unwrap_err();
    assert!(err.to_string().contains("at the workspace root"), "{err}");
}

#[test]
fn unresolved_dependencies_are_parse_errors() {
    let repo = UvRepo::new();
    repo.replace(
        "uv.lock",
        "source = { editable = \"packages/svc-beta\" }\ndependencies = [",
        "source = { editable = \"packages/svc-beta\" }\ndependencies = [\n    { name = \"ghost\" },",
    );
    let ws = repo.workspace();
    let err = ws.closure(&ws.image("beta").unwrap()).unwrap_err();
    assert!(matches!(err, CoreError::Parse { .. }), "{err:?}");
    assert!(err.to_string().contains("ghost"), "{err}");
}

#[test]
fn loads_from_a_directory_or_a_member_manifest() {
    let repo = UvRepo::new();
    for path in [
        repo.root(),
        repo.root().join("packages/svc-alpha/pyproject.toml"),
    ] {
        let ws = Workspace::load(Some(&path)).unwrap();
        assert_eq!(ws.member_noun(), "package", "{path}");
        assert_eq!(
            ws.root().canonicalize_utf8().unwrap(),
            repo.root().canonicalize_utf8().unwrap()
        );
    }
}

#[test]
fn a_missing_lockfile_is_an_error() {
    let repo = UvRepo::new();
    std::fs::remove_file(repo.root().join("uv.lock")).unwrap();
    let err = Workspace::load(Some(&repo.root().join("pyproject.toml")))
        .err()
        .expect("load must fail");
    assert!(err.to_string().contains("uv lock"), "{err}");
}

#[test]
fn an_unknown_lockfile_version_is_an_error() {
    let repo = UvRepo::new();
    repo.replace("uv.lock", "version = 1\nrevision", "version = 2\nrevision");
    let err = Workspace::load(Some(&repo.root().join("pyproject.toml")))
        .err()
        .expect("load must fail");
    assert!(
        err.to_string().contains("unsupported lockfile version 2"),
        "{err}"
    );
}

#[test]
fn input_set_carries_uv_globals_and_pins() {
    let repo = UvRepo::new();
    let ws = repo.workspace();
    let set = inputs::resolve(&ws, &ws.image("svc-alpha").unwrap()).unwrap();
    for path in [".python-version", "uv.toml", "docker/base.Dockerfile"] {
        assert!(set.paths.contains(Utf8Path::new(path)), "{path}");
    }
    let six = &set.external_packages["six"];
    assert!(
        six.iter()
            .all(|p| p.starts_with("1.16.0@registry+https://pypi.org/simple#")),
        "{six:?}"
    );
}

/// (name, builds?) per target, in plan order.
fn decisions(plan: &BuildPlan) -> Vec<(&str, bool)> {
    plan.targets
        .iter()
        .map(|t| (t.name.as_str(), matches!(t.decision, Decision::Build)))
        .collect()
}

fn closure(ws: &Workspace, image: &str) -> Closure {
    ws.closure(&ws.image(image).unwrap()).unwrap()
}

fn members(closure: &Closure) -> Vec<&str> {
    closure.members.values().map(String::as_str).collect()
}

fn externals(closure: &Closure) -> Vec<&str> {
    closure
        .external_packages
        .keys()
        .map(String::as_str)
        .collect()
}

fn assert_config_error(repo: &UvRepo, expected: &str) {
    match repo.workspace().images().unwrap_err() {
        CoreError::Config { message, .. } => {
            assert!(message.contains(expected), "message: {message}")
        }
        other => panic!("expected Config error, got {other:?}"),
    }
}

/// A throwaway git repo seeded with the uv fixture.
struct UvRepo {
    dir: tempfile::TempDir,
}

impl UvRepo {
    fn new() -> Self {
        let fixture =
            Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/uv-demo");
        let dir = tempfile::tempdir().unwrap();
        copy_tree(fixture.as_std_path(), dir.path());
        let repo = Self { dir };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit("chore: seed demo");
        repo
    }

    fn root(&self) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(self.dir.path().to_path_buf()).unwrap()
    }

    fn workspace(&self) -> Workspace {
        Workspace::load(Some(&self.root().join("pyproject.toml"))).unwrap()
    }

    fn vcs(&self) -> GitCli {
        GitCli::discover(&self.root()).unwrap()
    }

    fn diff_plan(&self, base: &str) -> BuildPlan {
        strategy::plan(
            &self.workspace(),
            &self.vcs(),
            &Strategy::Diff {
                base: base.to_owned(),
                base_is_merge_base: false,
            },
            &PlanOptions::default(),
        )
        .unwrap()
    }

    fn hash_plan(&self) -> BuildPlan {
        strategy::plan(
            &self.workspace(),
            &self.vcs(),
            &Strategy::Hash {
                probe: &NeverExists,
            },
            &PlanOptions::default(),
        )
        .unwrap()
    }

    fn head(&self) -> String {
        self.git_out(&["rev-parse", "HEAD"])
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root().join(path)).unwrap()
    }

    fn write(&self, path: &str, contents: &str) {
        std::fs::write(self.root().join(path), contents).unwrap();
    }

    fn append(&self, path: &str, suffix: &str) {
        let mut text = self.read(path);
        text.push_str(suffix);
        self.write(path, &text);
    }

    fn replace(&self, path: &str, from: &str, to: &str) {
        let text = self.read(path);
        assert!(text.contains(from), "{path} does not contain {from:?}");
        self.write(path, &text.replace(from, to));
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn git(&self, args: &[&str]) {
        self.git_out(args);
    }

    fn git_out(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == ".venv" || name == "__pycache__" || name == ".DS_Store" {
            continue;
        }
        let dest = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

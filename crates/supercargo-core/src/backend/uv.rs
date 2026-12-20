//! The uv backend: a uv workspace read from its committed `uv.lock`, with
//! configuration in `[tool.supercargo]` tables of the root and member
//! `pyproject.toml` files. uv itself never runs: the lockfile already records
//! the resolved graph, the way Cargo.lock does for guppy.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;

use crate::backend::{Backend, Member, NamedClosure, ReadFile, Vocab};
use crate::config::{self, ImageConfig, WorkspaceConfig};
use crate::lockfile::Packages;
use crate::workspace::{ImageTarget, normalize_ws_path};
use crate::{Error, Result};

const MANIFEST: &str = "pyproject.toml";
const LOCKFILE: &str = "uv.lock";

/// The `uv.lock` format version this parser reads. uv bumps it on breaking
/// format changes; reading a newer one could silently miss dependencies.
const LOCK_VERSION: u32 = 1;

/// Paths that invalidate every uv image regardless of configuration.
pub(crate) const UV_IMPLICIT_GLOBAL_PATHS: &[&str] =
    &[".python-version", ".python-versions", "uv.toml"];

/// Source kinds that point into the local filesystem: the package's files
/// are inputs, like a workspace crate's directory.
const LOCAL_SOURCES: &[&str] = &["editable", "virtual", "path", "directory"];

#[derive(Debug, Deserialize)]
struct Lock {
    version: Option<u32>,
    #[serde(default)]
    package: Vec<LockPackage>,
    #[serde(default)]
    manifest: Option<LockManifest>,
}

#[derive(Debug, Deserialize)]
struct LockManifest {
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct LockPackage {
    name: String,
    /// Absent for packages with a dynamic version.
    version: Option<String>,
    #[serde(default)]
    source: BTreeMap<String, toml::Value>,
    #[serde(default)]
    dependencies: Vec<LockDep>,
    #[serde(default, rename = "optional-dependencies")]
    optional_dependencies: BTreeMap<String, Vec<LockDep>>,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: BTreeMap<String, Vec<LockDep>>,
    sdist: Option<Artifact>,
    #[serde(default)]
    wheels: Vec<Artifact>,
}

#[derive(Debug, Deserialize)]
struct LockDep {
    name: String,
    #[serde(default)]
    extra: Vec<String>,
    /// Set when the name resolves at several versions or sources.
    version: Option<String>,
    source: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Debug, Deserialize)]
struct Artifact {
    hash: Option<String>,
}

impl LockPackage {
    /// The workspace-relative path of a local source, if this is one.
    fn local_path(&self) -> Option<&str> {
        LOCAL_SOURCES
            .iter()
            .find_map(|kind| self.source.get(*kind).and_then(toml::Value::as_str))
    }

    /// `version@source`, plus a digest of the artifact hashes so a re-upload
    /// under the same version and URL still registers as a change.
    fn pin(&self) -> String {
        let version = self.version.as_deref().unwrap_or("dynamic");
        let mut pin = format!("{version}@{}", source_string(&self.source));
        let mut hashes: Vec<&str> = self
            .sdist
            .iter()
            .chain(&self.wheels)
            .filter_map(|a| a.hash.as_deref())
            .collect();
        if !hashes.is_empty() {
            hashes.sort_unstable();
            let digest = blake3::hash(hashes.join("\n").as_bytes()).to_hex();
            pin.push('#');
            pin.push_str(&digest.as_str()[..16]);
        }
        pin
    }

    fn matches(&self, dep: &LockDep) -> bool {
        self.name == dep.name
            && dep
                .version
                .as_ref()
                .is_none_or(|v| self.version.as_ref() == Some(v))
            && dep.source.as_ref().is_none_or(|s| *s == self.source)
    }
}

fn source_string(source: &BTreeMap<String, toml::Value>) -> String {
    source
        .iter()
        .map(|(kind, value)| match value.as_str() {
            Some(s) => format!("{kind}+{s}"),
            None => format!("{kind}+{value}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_lock_text(text: &str) -> Result<Lock> {
    let error = |message: String| Error::Parse {
        path: Utf8PathBuf::from(LOCKFILE),
        message,
    };
    let lock: Lock = toml::from_str(text).map_err(|e| error(e.to_string()))?;
    match lock.version {
        Some(LOCK_VERSION) => Ok(lock),
        Some(other) => Err(error(format!(
            "unsupported lockfile version {other}; supercargo reads version {LOCK_VERSION}"
        ))),
        None => Err(error("lockfile has no version".to_owned())),
    }
}

/// PEP 503 name normalization: lowercase, runs of `-`, `_`, `.` become `-`.
/// uv.lock stores normalized names; PEP 735 group names normalize the same way.
pub(crate) fn normalize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

pub(crate) struct Uv {
    root: Utf8PathBuf,
    config: WorkspaceConfig,
    lock: Lock,
    members: Vec<Member>,
    /// Dependency groups each member declares, normalized.
    groups: BTreeMap<String, BTreeSet<String>>,
}

impl Uv {
    /// Load the uv workspace rooted at `root` (the directory of `uv.lock`).
    pub(crate) fn load(root: &Utf8Path) -> Result<Self> {
        let root_manifest = root.join(MANIFEST);
        let root_doc = read_toml(&root_manifest)?;
        let config =
            config::from_metadata_table::<WorkspaceConfig>(&tool_table(&root_doc), &root_manifest)?
                .unwrap_or_default();

        let lock_path = root.join(LOCKFILE);
        let text = std::fs::read_to_string(&lock_path).map_err(|e| Error::Parse {
            path: lock_path.clone(),
            message: format!("{e}; run `uv lock` and commit the lockfile"),
        })?;
        let lock = parse_lock_text(&text)?;

        // A single-project lock has no [manifest]; its only member is the
        // root, which cannot be an image anyway.
        let workspace_members: BTreeSet<String> = lock
            .manifest
            .iter()
            .flat_map(|m| &m.members)
            .map(|m| normalize_name(m))
            .collect();

        let mut members = Vec::new();
        let mut groups = BTreeMap::new();
        for package in &lock.package {
            let Some(path) = package.local_path() else {
                continue;
            };
            let manifest_rel = Utf8Path::new(path).join(MANIFEST);
            // A path escaping the root stays a member without a directory, so
            // the error surfaces only if an image's closure reaches it.
            let dir = normalize_ws_path(Utf8Path::new(path), &root_manifest).ok();
            let manifest = root.join(&manifest_rel);
            let is_workspace_member = workspace_members.contains(&package.name);

            let mut member = Member {
                name: package.name.clone(),
                manifest: manifest.clone(),
                dir,
                images: None,
                binaries: Vec::new(),
            };
            let mut declared: BTreeSet<String> = package
                .dev_dependencies
                .keys()
                .map(|g| normalize_name(g))
                .collect();
            // The root's [tool.supercargo] is the workspace configuration.
            if is_workspace_member && path != "." {
                let doc = read_toml(&manifest)?;
                member.images = config::images_from_metadata_table(&tool_table(&doc), &manifest)?;
                for key in ["scripts", "gui-scripts"] {
                    if let Some(scripts) = doc
                        .get("project")
                        .and_then(|p| p.get(key))
                        .and_then(toml::Value::as_table)
                    {
                        member.binaries.extend(scripts.keys().cloned());
                    }
                }
                if let Some(table) = doc.get("dependency-groups").and_then(toml::Value::as_table) {
                    declared.extend(table.keys().map(|g| normalize_name(g)));
                }
            }
            groups.insert(package.name.clone(), declared);
            members.push(member);
        }

        Ok(Self {
            root: root.to_owned(),
            config,
            lock,
            members,
            groups,
        })
    }

    fn local_package(&self, name: &str) -> Result<usize> {
        let name = normalize_name(name);
        self.lock
            .package
            .iter()
            .position(|p| p.name == name && p.local_path().is_some())
            .ok_or(Error::UnknownImage(name))
    }
}

/// The `[tool]` table of a pyproject document as JSON, the shape the shared
/// config readers take.
fn tool_table(doc: &toml::Table) -> serde_json::Value {
    doc.get("tool")
        .and_then(|t| serde_json::to_value(t).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn read_toml(path: &Utf8Path) -> Result<toml::Table> {
    let text = std::fs::read_to_string(path)?;
    text.parse().map_err(|e: toml::de::Error| Error::Parse {
        path: path.to_owned(),
        message: e.to_string(),
    })
}

impl Backend for Uv {
    fn root(&self) -> &Utf8Path {
        &self.root
    }

    fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    fn vocab(&self) -> Vocab {
        Vocab {
            member: "package",
            image_table: "[tool.supercargo]",
            image_key: "tool.supercargo",
            workspace_key: "the root tool.supercargo",
            binary: "[project.scripts] entry",
        }
    }

    fn requires_binary(&self) -> bool {
        false
    }

    fn canonical_name(&self, name: &str) -> String {
        normalize_name(name)
    }

    fn validate_image(&self, member: &Member, cfg: &ImageConfig) -> Result<()> {
        let declared = self.groups.get(&member.name);
        for group in &cfg.groups {
            if !declared.is_some_and(|d| d.contains(&normalize_name(group))) {
                return Err(Error::Config {
                    manifest: member.manifest.clone(),
                    message: format!(
                        "groups entry {group} is not a dependency group of package {}",
                        member.name
                    ),
                });
            }
        }
        Ok(())
    }

    fn members(&self) -> Result<Vec<Member>> {
        Ok(self.members.clone())
    }

    fn closure(&self, target: &ImageTarget) -> Result<NamedClosure> {
        let packages = &self.lock.package;
        let groups: BTreeSet<String> = target
            .config
            .groups
            .iter()
            .map(|g| normalize_name(g))
            .collect();

        // Work items: (package index, extras to follow; None = all).
        let mut queue: VecDeque<(usize, Option<Vec<String>>, bool)> = VecDeque::new();
        queue.push_back((self.local_package(&target.crate_name)?, None, true));
        for name in &target.config.extra_crates {
            queue.push_back((self.local_package(name)?, None, true));
        }

        let mut seen: BTreeSet<usize> = BTreeSet::new();
        let mut seen_extras: BTreeSet<(usize, String)> = BTreeSet::new();
        let mut seen_roots: BTreeSet<usize> = BTreeSet::new();
        while let Some((index, extras, is_root)) = queue.pop_front() {
            let package = &packages[index];
            let mut edges: Vec<&LockDep> = Vec::new();
            if seen.insert(index) {
                edges.extend(&package.dependencies);
            }
            // The image's own packages count every extra and the configured
            // groups: which extras the Dockerfile installs is not visible.
            let wanted: Vec<&String> = match &extras {
                None => package.optional_dependencies.keys().collect(),
                Some(list) => list.iter().collect(),
            };
            for extra in wanted {
                if seen_extras.insert((index, extra.clone()))
                    && let Some(deps) = package.optional_dependencies.get(extra)
                {
                    edges.extend(deps);
                }
            }
            if is_root && seen_roots.insert(index) {
                for (group, deps) in &package.dev_dependencies {
                    if groups.contains(&normalize_name(group)) {
                        edges.extend(deps);
                    }
                }
            }
            for dep in edges {
                let mut found = false;
                for (candidate, p) in packages.iter().enumerate() {
                    if p.matches(dep) {
                        found = true;
                        queue.push_back((candidate, Some(dep.extra.clone()), false));
                    }
                }
                if !found {
                    return Err(Error::Parse {
                        path: Utf8PathBuf::from(LOCKFILE),
                        message: format!(
                            "{} depends on {}, which the lockfile does not resolve",
                            package.name, dep.name
                        ),
                    });
                }
            }
        }

        let mut closure = NamedClosure::default();
        for index in seen {
            let package = &packages[index];
            if package.local_path().is_some() {
                closure.members.insert(package.name.clone());
            } else {
                closure
                    .external_packages
                    .entry(package.name.clone())
                    .or_default()
                    .insert(package.pin());
            }
        }
        Ok(closure)
    }

    fn lockfile(&self) -> &'static str {
        LOCKFILE
    }

    fn parse_lock(&self, text: &str) -> Result<Packages> {
        let mut packages = Packages::new();
        for package in parse_lock_text(text)?.package {
            packages
                .entry(package.name.clone())
                .or_default()
                .insert(package.pin());
        }
        Ok(packages)
    }

    fn implicit_global_paths(&self) -> &'static [&'static str] {
        UV_IMPLICIT_GLOBAL_PATHS
    }

    fn fingerprint_files(&self) -> &'static [&'static str] {
        &[MANIFEST, LOCKFILE]
    }

    fn fingerprint(&self, read: &ReadFile<'_>) -> Result<String> {
        let manifest = read(Utf8Path::new(MANIFEST))?;
        let lock = read(Utf8Path::new(LOCKFILE))?;
        uv_fingerprint(manifest.as_deref(), lock.as_deref())
    }
}

/// Hash of the root pyproject.toml and the lockfile's top-level settings,
/// with what closures and pins already cover stripped out.
///
/// A dependency bump shows up through each image's pins and a member-list
/// change through its closure; what remains (`requires-python`, resolution
/// options, other tool tables, etc.) may affect every build, so any change to
/// it invalidates every image.
pub(crate) fn uv_fingerprint(manifest: Option<&str>, lock: Option<&str>) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    if let Some(text) = manifest {
        let path = Utf8Path::new(MANIFEST);
        let mut doc = parse_table(text, path)?;
        if let Some(project) = doc.get_mut("project").and_then(|p| p.as_table_mut()) {
            // Root requirements resolve into the lockfile pins; a root that
            // is itself in a closure is rejected (see `member_dir`).
            project.remove("dependencies");
            project.remove("optional-dependencies");
        }
        doc.remove("dependency-groups");
        if let Some(tool) = doc.get_mut("tool").and_then(|t| t.as_table_mut()) {
            // Supercargo's own config changes the plan, not the artifact.
            tool.remove("supercargo");
            if let Some(uv) = tool.get_mut("uv").and_then(|u| u.as_table_mut()) {
                uv.remove("workspace");
                uv.remove("sources");
                uv.remove("dev-dependencies");
            }
        }
        hasher.update(b"manifest\0");
        hasher.update(serialize(&doc, path)?.as_bytes());
    }
    if let Some(text) = lock {
        let path = Utf8Path::new(LOCKFILE);
        let mut doc = parse_table(text, path)?;
        // Covered by the pins and closures; the format version is not an
        // input to the build.
        for key in ["package", "manifest", "version", "revision"] {
            doc.remove(key);
        }
        hasher.update(b"\0lock\0");
        hasher.update(serialize(&doc, path)?.as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn parse_table(text: &str, path: &Utf8Path) -> Result<toml::Table> {
    text.parse().map_err(|e: toml::de::Error| Error::Parse {
        path: path.to_owned(),
        message: e.to_string(),
    })
}

fn serialize(doc: &toml::Table, path: &Utf8Path) -> Result<String> {
    toml::to_string(doc).map_err(|e| Error::Parse {
        path: path.to_owned(),
        message: format!("failed to re-serialize: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use crate::backend::uv::{normalize_name, parse_lock_text, uv_fingerprint};

    #[test]
    fn names_normalize_per_pep_503() {
        assert_eq!(normalize_name("Typing_Extensions"), "typing-extensions");
        assert_eq!(normalize_name("a.-_b"), "a-b");
        assert_eq!(normalize_name("svc-alpha"), "svc-alpha");
    }

    #[test]
    fn pins_carry_version_source_and_artifacts() {
        let lock = parse_lock_text(LOCK).unwrap();
        let pin = lock.package[0].pin();
        assert!(
            pin.starts_with("1.16.0@registry+https://pypi.org/simple#"),
            "{pin}"
        );

        let rehashed = parse_lock_text(&LOCK.replace("sha256:aaa", "sha256:bbb")).unwrap();
        assert_ne!(rehashed.package[0].pin(), pin, "artifact hash change");

        let git = parse_lock_text(&LOCK.replace(
            "registry = \"https://pypi.org/simple\"",
            "git = \"https://github.com/x/six?rev=abc#abc\"",
        ))
        .unwrap();
        assert_ne!(git.package[0].pin(), pin, "source switch");
    }

    #[test]
    fn dynamic_versions_and_bare_packages_pin() {
        let lock =
            parse_lock_text("version = 1\n[[package]]\nname = \"x\"\nsource = { url = \"u\" }\n")
                .unwrap();
        assert_eq!(lock.package[0].pin(), "dynamic@url+u");
    }

    #[test]
    fn invalid_lockfiles_are_parse_errors() {
        for (text, expected) in [
            ("version = 1\npackage = 1", "invalid type"),
            ("version = 2", "unsupported lockfile version 2"),
            ("revision = 1", "no version"),
        ] {
            let err = parse_lock_text(text).unwrap_err();
            assert!(matches!(err, crate::Error::Parse { .. }), "{err:?}");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn fingerprint_ignores_covered_sections() {
        let base = fp(MANIFEST, LOCK);
        let bumped = MANIFEST.replace("six==1.16.0", "six==1.17.0");
        assert_eq!(fp(&bumped, LOCK), base, "root dependency");
        let members = MANIFEST.replace("\"packages/*\"", "\"packages/*\", \"libs/*\"");
        assert_eq!(fp(&members, LOCK), base, "member list");
        let registry = MANIFEST.replace("example.com", "example.org");
        assert_eq!(fp(&registry, LOCK), base, "supercargo config");
        let relocked = LOCK
            .replace("1.16.0", "1.17.0")
            .replace("revision = 1", "revision = 2");
        assert_eq!(fp(MANIFEST, &relocked), base, "lock pins and format");
    }

    #[test]
    fn fingerprint_tracks_global_settings() {
        let base = fp(MANIFEST, LOCK);
        let python = LOCK.replace(">=3.11", ">=3.12");
        assert_ne!(fp(MANIFEST, &python), base, "requires-python");
        let tool = MANIFEST.replace("line-length = 100", "line-length = 88");
        assert_ne!(fp(&tool, LOCK), base, "other tool tables");
        assert_ne!(
            uv_fingerprint(None, Some(LOCK)).unwrap(),
            base,
            "missing manifest"
        );
        assert_ne!(
            uv_fingerprint(Some(MANIFEST), None).unwrap(),
            base,
            "missing lock"
        );
    }

    #[test]
    fn invalid_root_manifest_is_a_parse_error() {
        assert!(matches!(
            uv_fingerprint(Some("not = [valid"), None),
            Err(crate::Error::Parse { .. })
        ));
    }

    const MANIFEST: &str = r#"
[project]
name = "root"
version = "0.1.0"
dependencies = ["six==1.16.0"]

[tool.uv.workspace]
members = ["packages/*"]

[tool.supercargo]
registry = "registry.example.com"

[tool.ruff]
line-length = 100
"#;

    const LOCK: &str = r#"
version = 1
revision = 1
requires-python = ">=3.11"

[[package]]
name = "six"
version = "1.16.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://x/six.tar.gz", hash = "sha256:aaa" }
"#;

    fn fp(manifest: &str, lock: &str) -> String {
        uv_fingerprint(Some(manifest), Some(lock)).unwrap()
    }
}

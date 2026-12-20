//! The workspace as supercargo sees it: members and supercargo configuration
//! from an ecosystem backend, and the per-image dependency closures derived
//! from them.

use std::collections::{BTreeMap, BTreeSet};

use camino::{Utf8Path, Utf8PathBuf};
use guppy::graph::PackageGraph;

use crate::backend::cargo::Cargo;
use crate::backend::{Backend, Member};
use crate::config::{ImageConfig, WorkspaceConfig};
use crate::{Error, Result};

/// Lexically resolve `.` and `..` segments in a workspace-relative path, so a
/// crate-relative reference like `../../docker/ingest.Dockerfile` (a shared
/// Dockerfile directory at the workspace root) becomes a valid git pathspec.
/// Escaping the workspace root is an error: every input must live inside it.
pub(crate) fn normalize_ws_path(path: &Utf8Path, manifest: &Utf8Path) -> Result<Utf8PathBuf> {
    use camino::Utf8Component;

    let mut parts: Vec<&str> = Vec::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(Error::Config {
                        manifest: manifest.to_owned(),
                        message: format!("path {path} escapes the workspace root"),
                    });
                }
            }
            Utf8Component::Normal(part) => parts.push(part),
            Utf8Component::RootDir | Utf8Component::Prefix(_) => {
                return Err(Error::Config {
                    manifest: manifest.to_owned(),
                    message: format!("absolute paths are not supported: {path}"),
                });
            }
        }
    }
    Ok(parts.iter().collect())
}

/// A workspace member that packages into a Docker image, discovered via its
/// supercargo table (`[package.metadata.supercargo]` for cargo).
#[derive(Debug, Clone)]
pub struct ImageTarget {
    /// Image name without the registry prefix.
    pub name: String,
    /// The owning workspace member (crate or package).
    pub crate_name: String,
    /// Absolute path of the owning member's manifest.
    pub manifest: Utf8PathBuf,
    /// Member directory relative to the workspace root.
    pub crate_dir: Utf8PathBuf,
    /// Dockerfile path relative to the workspace root.
    pub dockerfile: Utf8PathBuf,
    /// Docker build context relative to the workspace root (`.` = root).
    pub context: Utf8PathBuf,
    /// The member's image configuration.
    pub config: ImageConfig,
}

/// The build-relevant dependency closure of one image: every transitive
/// dependency reachable without following dev-only edges.
#[derive(Debug, Clone, Default)]
pub struct Closure {
    /// Workspace members in the closure: member directory (relative to the
    /// workspace root) -> member name. Includes the image's own member.
    pub members: BTreeMap<Utf8PathBuf, String>,
    /// Resolved external packages as `name` -> set of pins. This *is* the
    /// image's lockfile subset: the backend resolves from the same lockfile
    /// the build uses.
    pub external_packages: BTreeMap<String, BTreeSet<String>>,
}

impl Closure {
    /// The closure member owning a workspace-relative path, if any.
    pub fn owning_member(&self, path: &Utf8Path) -> Option<(&Utf8Path, &str)> {
        // Longest-prefix match so nested member dirs attribute correctly.
        self.members
            .iter()
            .filter(|(dir, _)| path.starts_with(dir))
            .max_by_key(|(dir, _)| dir.as_str().len())
            .map(|(dir, name)| (dir.as_path(), name.as_str()))
    }
}

/// A loaded workspace: an ecosystem backend plus supercargo config.
pub struct Workspace {
    backend: Box<dyn Backend>,
}

impl Workspace {
    /// Load the workspace containing `manifest_path` (a Cargo.toml path or a
    /// directory) by running `cargo metadata`.
    pub fn load(manifest_path: Option<&Utf8Path>) -> Result<Self> {
        let mut cmd = guppy::MetadataCommand::new();
        if let Some(path) = manifest_path {
            cmd.manifest_path(path);
        }
        let graph = cmd.build_graph()?;
        Self::from_graph(graph)
    }

    /// Wrap an already-built cargo package graph.
    pub fn from_graph(graph: PackageGraph) -> Result<Self> {
        Ok(Self {
            backend: Box::new(Cargo::new(graph)?),
        })
    }

    pub(crate) fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    /// Absolute workspace root.
    pub fn root(&self) -> &Utf8Path {
        self.backend.root()
    }

    /// Workspace-level supercargo configuration.
    pub fn config(&self) -> &WorkspaceConfig {
        self.backend.config()
    }

    /// What a workspace member is called in this ecosystem, e.g. `crate`.
    pub fn member_noun(&self) -> &'static str {
        self.backend.vocab().member
    }

    /// The table that opts a member in, e.g. `[package.metadata.supercargo]`.
    pub fn image_table(&self) -> &'static str {
        self.backend.vocab().image_table
    }

    /// Images of the workspace members that opted in, one image per table or
    /// per `images` entry. Sorted by image name; names are unique.
    pub fn images(&self) -> Result<Vec<ImageTarget>> {
        let vocab = self.backend.vocab();
        let members = self.backend.members()?;
        let mut targets = Vec::new();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for member in &members {
            let Some(cfgs) = &member.images else {
                continue;
            };
            if self.backend.requires_binary() && member.binaries.is_empty() {
                return Err(Error::Config {
                    manifest: member.manifest.clone(),
                    message: format!(
                        "{} {} has {} but no {}",
                        vocab.member, member.name, vocab.image_table, vocab.binary
                    ),
                });
            }
            for cfg in cfgs {
                let target = self.image_target(member, &members, cfg.clone())?;
                if let Some(other) = seen.insert(target.name.clone(), target.crate_name.clone()) {
                    let users = if other == target.crate_name {
                        format!("twice by {} {other}", vocab.member)
                    } else {
                        format!("by {}s {other} and {}", vocab.member, target.crate_name)
                    };
                    return Err(Error::Config {
                        manifest: member.manifest.clone(),
                        message: format!(
                            "image name {} is used {users}; set a distinct image",
                            target.name
                        ),
                    });
                }
                targets.push(target);
            }
        }
        targets.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(targets)
    }

    /// Names of workspace members that define at least one binary.
    pub fn binary_crates(&self) -> Result<Vec<String>> {
        Ok(self
            .backend
            .members()?
            .into_iter()
            .filter(|m| !m.binaries.is_empty())
            .map(|m| m.name)
            .collect())
    }

    /// Find one image by image name, or by member name when the member
    /// packages exactly one image.
    pub fn image(&self, name: &str) -> Result<ImageTarget> {
        let images = self.images()?;
        if let Some(target) = images.iter().find(|t| t.name == name) {
            return Ok(target.clone());
        }
        let mut of_crate: Vec<ImageTarget> = images
            .into_iter()
            .filter(|t| t.crate_name == name)
            .collect();
        match of_crate.len() {
            0 => Err(Error::UnknownImage(name.to_owned())),
            1 => Ok(of_crate.remove(0)),
            _ => Err(Error::AmbiguousImage {
                name: name.to_owned(),
                images: of_crate.into_iter().map(|t| t.name).collect(),
            }),
        }
    }

    fn image_target(
        &self,
        member: &Member,
        members: &[Member],
        cfg: ImageConfig,
    ) -> Result<ImageTarget> {
        let vocab = self.backend.vocab();
        let error = |message: String| Error::Config {
            manifest: member.manifest.clone(),
            message,
        };
        let crate_dir = member_dir(member)?;
        let dockerfile = match &cfg.dockerfile {
            Some(path) => normalize_ws_path(&crate_dir.join(path), &member.manifest)?,
            None => {
                let crate_local = crate_dir.join("Dockerfile");
                if self.root().join(&crate_local).exists() {
                    crate_local
                } else if let Some(fallback) = &self.config().default_dockerfile {
                    fallback.clone()
                } else {
                    return Err(error(format!(
                        "no Dockerfile for image {}: add {crate_local}, set \
                         {}.dockerfile, or set {}.default_dockerfile",
                        member.name, vocab.image_key, vocab.workspace_key
                    )));
                }
            }
        };
        if let Some(bin) = &cfg.bin
            && !member.binaries.contains(bin)
        {
            return Err(error(format!(
                "bin {bin} is not a {} of {} {}",
                vocab.binary, vocab.member, member.name
            )));
        }
        for name in &cfg.extra_crates {
            if !members.iter().any(|m| m.name == *name) {
                return Err(error(format!(
                    "extra_crates entry {name} is not a workspace member"
                )));
            }
        }
        Ok(ImageTarget {
            name: cfg.image.clone().unwrap_or_else(|| member.name.clone()),
            crate_name: member.name.clone(),
            manifest: member.manifest.clone(),
            crate_dir,
            dockerfile,
            context: cfg
                .context
                .clone()
                .unwrap_or_else(|| Utf8PathBuf::from(".")),
            config: cfg,
        })
    }

    /// Compute the dependency closure of one image, excluding dev-only edges:
    /// a change to a dev-dependency (or a member reachable only through one)
    /// must not rebuild images. The closures of `extra_crates` are unioned in.
    pub fn closure(&self, target: &ImageTarget) -> Result<Closure> {
        let named = self.backend.closure(target)?;
        let mut members: BTreeMap<&str, &Member> = BTreeMap::new();
        let all = self.backend.members()?;
        for member in &all {
            members.insert(member.name.as_str(), member);
        }
        let mut closure = Closure {
            members: BTreeMap::new(),
            external_packages: named.external_packages,
        };
        for name in &named.members {
            let member = members
                .get(name.as_str())
                .ok_or_else(|| Error::UnknownImage(name.clone()))?;
            closure.members.insert(member_dir(member)?, name.clone());
        }
        Ok(closure)
    }
}

/// A member's directory, relative to the workspace root.
fn member_dir(member: &Member) -> Result<Utf8PathBuf> {
    let error = |message: &str| Error::Config {
        manifest: member.manifest.clone(),
        message: message.to_owned(),
    };
    match &member.dir {
        None => Err(error(
            "workspace members outside the workspace root are not supported",
        )),
        Some(dir) if dir.as_str().is_empty() => Err(error(
            "a package at the workspace root would make every file an input; \
             move it into a subdirectory",
        )),
        Some(dir) => Ok(dir.clone()),
    }
}

#[cfg(test)]
mod tests {
    use camino::{Utf8Path, Utf8PathBuf};

    use crate::Error;
    use crate::backend::Member;
    use crate::workspace::{member_dir, normalize_ws_path};

    #[test]
    fn members_at_or_outside_the_root_are_config_errors() {
        for (dir, expected) in [
            (None, "outside the workspace root"),
            (Some(""), "at the workspace root"),
        ] {
            let member = Member {
                name: "a".to_owned(),
                manifest: "Cargo.toml".into(),
                dir: dir.map(Utf8PathBuf::from),
                images: None,
                binaries: Vec::new(),
            };
            let err = member_dir(&member).unwrap_err();
            assert!(matches!(err, Error::Config { .. }), "{err:?}");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn dot_segments_resolve_lexically() {
        let manifest = Utf8Path::new("crates/ingest/Cargo.toml");
        let cases = [
            (
                "crates/ingest/../../docker/ingest.Dockerfile",
                "docker/ingest.Dockerfile",
            ),
            ("crates/ingest/./Dockerfile", "crates/ingest/Dockerfile"),
            ("crates/ingest/Dockerfile", "crates/ingest/Dockerfile"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                normalize_ws_path(Utf8Path::new(input), manifest).unwrap(),
                Utf8PathBuf::from(expected),
                "input: {input}"
            );
        }
    }

    #[test]
    fn escaping_the_workspace_root_is_an_error() {
        let manifest = Utf8Path::new("crates/ingest/Cargo.toml");
        for bad in ["../outside", "crates/../../outside", "/etc/passwd"] {
            assert!(
                matches!(
                    normalize_ws_path(Utf8Path::new(bad), manifest),
                    Err(Error::Config { .. })
                ),
                "input: {bad}"
            );
        }
    }
}

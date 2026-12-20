//! The cargo backend: a guppy package graph built from `cargo metadata`, with
//! configuration in `[workspace.metadata]` and `[package.metadata]` tables.

use camino::{Utf8Path, Utf8PathBuf};
use guppy::graph::{BuildTargetId, DependencyDirection, PackageGraph};

use crate::backend::{Backend, Member, NamedClosure, ReadFile, Vocab};
use crate::config::{self, ImageConfig, WorkspaceConfig};
use crate::inputs::{IMPLICIT_GLOBAL_PATHS, manifest_fingerprint};
use crate::lockfile::Packages;
use crate::workspace::ImageTarget;
use crate::{Error, Result};

const MANIFEST: &str = "Cargo.toml";

pub(crate) struct Cargo {
    graph: PackageGraph,
    config: WorkspaceConfig,
    root: Utf8PathBuf,
}

impl Cargo {
    pub(crate) fn new(graph: PackageGraph) -> Result<Self> {
        let ws = graph.workspace();
        let root = ws.root().to_owned();
        let config = config::from_metadata_table::<WorkspaceConfig>(
            ws.metadata_table(),
            &root.join(MANIFEST),
        )?
        .unwrap_or_default();
        Ok(Self {
            graph,
            config,
            root,
        })
    }

    fn package_id(&self, name: &str) -> Result<&guppy::PackageId> {
        self.graph
            .workspace()
            .member_by_name(name)
            .map(|p| p.id())
            .map_err(|_| Error::UnknownImage(name.to_owned()))
    }
}

impl Backend for Cargo {
    fn root(&self) -> &Utf8Path {
        &self.root
    }

    fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    fn vocab(&self) -> Vocab {
        Vocab {
            member: "crate",
            image_table: "[package.metadata.supercargo]",
            image_key: "package.metadata.supercargo",
            workspace_key: "workspace.metadata.supercargo",
            binary: "[[bin]] target",
        }
    }

    fn requires_binary(&self) -> bool {
        true
    }

    fn validate_image(&self, member: &Member, cfg: &ImageConfig) -> Result<()> {
        if cfg.groups.is_empty() {
            return Ok(());
        }
        Err(Error::Config {
            manifest: member.manifest.clone(),
            message: "groups is only supported in uv workspaces".to_owned(),
        })
    }

    fn members(&self) -> Result<Vec<Member>> {
        self.graph
            .workspace()
            .iter()
            .map(|package| {
                let manifest = package.manifest_path().to_owned();
                let dir = manifest
                    .parent()
                    .unwrap_or(&manifest)
                    .strip_prefix(&self.root)
                    .ok()
                    .map(Utf8Path::to_owned);
                let binaries = package
                    .build_targets()
                    .filter_map(|t| match t.id() {
                        BuildTargetId::Binary(name) => Some(name.to_owned()),
                        _ => None,
                    })
                    .collect();
                Ok(Member {
                    name: package.name().to_owned(),
                    images: config::images_from_metadata_table(
                        package.metadata_table(),
                        &manifest,
                    )?,
                    manifest,
                    dir,
                    binaries,
                })
            })
            .collect()
    }

    fn closure(&self, target: &ImageTarget) -> Result<NamedClosure> {
        let mut roots = vec![self.package_id(&target.crate_name)?];
        for name in &target.config.extra_crates {
            roots.push(self.package_id(name)?);
        }
        let set = self
            .graph
            .query_forward(roots)?
            .resolve_with_fn(|_, link| !link.dev_only());

        let mut closure = NamedClosure::default();
        for package in set.packages(DependencyDirection::Forward) {
            if package.in_workspace() {
                closure.members.insert(package.name().to_owned());
            } else {
                closure
                    .external_packages
                    .entry(package.name().to_owned())
                    .or_default()
                    .insert(package.version().to_string());
            }
        }
        Ok(closure)
    }

    fn lockfile(&self) -> &'static str {
        "Cargo.lock"
    }

    fn parse_lock(&self, text: &str) -> Result<Packages> {
        crate::lockfile::parse(text)
    }

    fn implicit_global_paths(&self) -> &'static [&'static str] {
        IMPLICIT_GLOBAL_PATHS
    }

    fn fingerprint_files(&self) -> &'static [&'static str] {
        &[MANIFEST]
    }

    fn fingerprint(&self, read: &ReadFile<'_>) -> Result<String> {
        let path = Utf8Path::new(MANIFEST);
        match read(path)? {
            Some(text) => manifest_fingerprint(&text, path),
            None => Ok("missing".to_owned()),
        }
    }
}

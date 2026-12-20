//! The interface between planning and one package ecosystem: member
//! discovery, per-member configuration, dependency closures, the lockfile
//! subset, and the root manifest fingerprint. Everything else (inputs,
//! hashing, strategies, emitters) works on what a backend returns.

use std::collections::{BTreeMap, BTreeSet};

use camino::{Utf8Path, Utf8PathBuf};

use crate::Result;
use crate::config::{ImageConfig, WorkspaceConfig};
use crate::lockfile::Packages;
use crate::workspace::ImageTarget;

pub(crate) mod cargo;
pub(crate) mod uv;

/// Ecosystem-specific words for messages and reasons, so a cargo user reads
/// `crate` and `Cargo.lock` where another backend says `package`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Vocab {
    /// What a workspace member is called: `crate`.
    pub member: &'static str,
    /// The table that opts a member in: `[package.metadata.supercargo]`.
    pub image_table: &'static str,
    /// The dotted key `dockerfile` lives under in a member manifest.
    pub image_key: &'static str,
    /// The dotted key `default_dockerfile` lives under.
    pub workspace_key: &'static str,
    /// What `bin` names: `[[bin]] target`.
    pub binary: &'static str,
}

/// A workspace member as planning sees it.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    /// Package name.
    pub name: String,
    /// Absolute manifest path, for error attribution.
    pub manifest: Utf8PathBuf,
    /// Directory relative to the workspace root; `None` when the member lives
    /// outside it. Empty for a member at the root itself.
    pub dir: Option<Utf8PathBuf>,
    /// The member's images, when it opted in.
    pub images: Option<Vec<ImageConfig>>,
    /// Names `bin` may take.
    pub binaries: Vec<String>,
}

/// An image's closure by member name, before directories are resolved.
#[derive(Debug, Default)]
pub(crate) struct NamedClosure {
    /// Workspace member names in the closure.
    pub members: BTreeSet<String>,
    /// External packages as `name` -> set of pins.
    pub external_packages: BTreeMap<String, BTreeSet<String>>,
}

/// Reads a workspace-relative file at some state of the tree (working tree or
/// a revision); `Ok(None)` when it does not exist there.
pub(crate) type ReadFile<'a> = dyn Fn(&Utf8Path) -> Result<Option<String>> + 'a;

/// One package ecosystem.
pub(crate) trait Backend {
    /// Absolute workspace root.
    fn root(&self) -> &Utf8Path;

    /// Workspace-level supercargo configuration.
    fn config(&self) -> &WorkspaceConfig;

    /// Ecosystem-specific words.
    fn vocab(&self) -> Vocab;

    /// Whether opting in requires the member to define a binary.
    fn requires_binary(&self) -> bool;

    /// A member name as the backend stores it, so user-written names
    /// (`extra_crates` entries) compare equal to discovered ones.
    fn canonical_name(&self, name: &str) -> String {
        name.to_owned()
    }

    /// Ecosystem-specific checks of one image's configuration.
    fn validate_image(&self, member: &Member, cfg: &ImageConfig) -> Result<()>;

    /// Every workspace member.
    fn members(&self) -> Result<Vec<Member>>;

    /// The build-relevant closure of an image: its member, its extra members,
    /// and everything they reach without dev-only edges.
    fn closure(&self, target: &ImageTarget) -> Result<NamedClosure>;

    /// Lockfile path, workspace-relative.
    fn lockfile(&self) -> &'static str;

    /// Parse the lockfile into pins keyed like [`NamedClosure`]'s externals.
    fn parse_lock(&self, text: &str) -> Result<Packages>;

    /// Paths that invalidate every image, besides the configured ones.
    fn implicit_global_paths(&self) -> &'static [&'static str];

    /// Workspace-relative files the global fingerprint reads.
    fn fingerprint_files(&self) -> &'static [&'static str];

    /// Fingerprint of the workspace-wide build settings not covered by
    /// closures and lockfile pins; any change invalidates every image.
    fn fingerprint(&self, read: &ReadFile<'_>) -> Result<String>;
}

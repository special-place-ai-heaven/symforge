use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::{CodeBackendError, CodeReadOp};
use crate::index_lifecycle::activation::ProjectSourceAuthority;

pub(crate) fn compatibility_read_op(tool: &str) -> Option<CodeReadOp> {
    match tool {
        "get_file_content" => Some(CodeReadOp::FileContent),
        "get_file_context" => Some(CodeReadOp::FileContext),
        "get_repo_map" => Some(CodeReadOp::RepoMap),
        "get_symbol_context" => Some(CodeReadOp::SymbolContext),
        _ => CodeReadOp::from_name(tool),
    }
}

pub(crate) fn visit_read_paths(
    op: CodeReadOp,
    args: &mut Map<String, Value>,
    mut visit: impl FnMut(&mut String) -> Result<(), CodeBackendError>,
) -> Result<(), CodeBackendError> {
    for spec in op.descriptor().params {
        match (spec.name, args.get_mut(spec.name)) {
            ("path" | "path_prefix", Some(Value::String(path))) => visit(path)?,
            ("paths", Some(Value::Array(paths))) => {
                for path in paths {
                    if let Value::String(path) = path {
                        visit(path)?;
                    }
                }
            }
            ("targets", Some(Value::Array(targets))) if op == CodeReadOp::GetSymbol => {
                for target in targets {
                    if let Some(Value::String(path)) = target.get_mut("path") {
                        visit(path)?;
                    }
                }
            }
            _ => {}
        }
    }
    if op == CodeReadOp::SymbolContext
        && let Some(Value::String(path)) = args.get_mut("file")
    {
        visit(path)?;
    }
    Ok(())
}

pub(crate) fn classify_read_path(path: &Path) -> Result<bool, CodeBackendError> {
    let absolute = path.is_absolute();
    if crate::paths::is_network_path(path)
        || crate::discovery::is_device_or_special_namespace(path)
        || path.components().any(|component| match component {
            Component::ParentDir => true,
            Component::RootDir => !absolute,
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                !absolute || !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            }
            _ => false,
        })
    {
        return Err(CodeBackendError::refusal(
            "invalid_path",
            "Read paths must use local filesystem components without parent traversal",
        ));
    }
    Ok(absolute)
}

fn read_ancestors_are_link_free(path: &Path) -> bool {
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(metadata) if !crate::paths::metadata_is_symlink_or_reparse(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            _ => return false,
        }
    }
    true
}

pub(crate) fn discover_read_checkout(
    path: &Path,
) -> Result<crate::domain::RootBinding, CodeBackendError> {
    use crate::domain::{RootCandidateSource, RootRequestMode, RootResolution, SourceAccessMode};

    let refused = || {
        CodeBackendError::refusal(
            "project_routing",
            "The absolute path does not name a local, ordinary Git checkout",
        )
    };
    if !classify_read_path(path)?
        || crate::paths::is_credential_directory_path(path)
        || crate::discovery::path_is_hard_scope_excluded(path)
    {
        return Err(refused());
    }

    let path = dunce::simplified(path);
    if !read_ancestors_are_link_free(path) {
        return Err(refused());
    }
    for ancestor in path.ancestors() {
        let marker = match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(marker) => marker,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(_) => return Err(refused()),
        };
        if marker.file_type().is_symlink() || !(marker.is_file() || marker.is_dir()) {
            return Err(refused());
        }
        let RootResolution::Bound(binding) = crate::discovery::resolve_root_candidate(
            ancestor,
            RootCandidateSource::GitAncestor,
            RootRequestMode::Automatic,
        ) else {
            return Err(refused());
        };
        if binding.access_mode != SourceAccessMode::NormalProject
            || crate::git::GitRepo::open_worktree_root(&binding.canonical_root).is_none()
        {
            return Err(refused());
        }
        return Ok(binding);
    }
    Err(refused())
}

pub(crate) fn is_checkout_root(path: &Path) -> bool {
    use crate::domain::{RootResolution, SourceAccessMode};

    let Ok(checkout) = discover_read_checkout(path) else {
        return false;
    };
    matches!(
        crate::protocol::tools::resolve_explicit_index_folder_root(path),
        RootResolution::Bound(binding)
            if binding.access_mode == SourceAccessMode::NormalProject
                && binding.canonical_root == checkout.canonical_root
    )
}

pub(crate) fn relative_to_checkout(path: &Path, root: &Path) -> Option<PathBuf> {
    let path = dunce::simplified(path);
    let root = dunce::simplified(root);
    if let Ok(relative) = path.strip_prefix(root) {
        return Some(relative.to_path_buf());
    }
    #[cfg(windows)]
    {
        let depth = path
            .components()
            .count()
            .checked_sub(root.components().count())?;
        let ancestor = path.ancestors().nth(depth)?;
        if read_ancestors_are_link_free(ancestor) && dunce::canonicalize(ancestor).ok()? == root {
            return path.strip_prefix(ancestor).ok().map(Path::to_path_buf);
        }
    }
    None
}

pub(crate) fn has_absolute_read_path(
    op: CodeReadOp,
    args: &Map<String, Value>,
) -> Result<bool, CodeBackendError> {
    let mut found = false;
    visit_read_paths(op, &mut args.clone(), |raw| {
        found |= classify_read_path(Path::new(raw))?;
        Ok(())
    })?;
    Ok(found)
}

pub(crate) fn read_receipt_matches(
    op: CodeReadOp,
    args: &Map<String, Value>,
    evidence: &crate::protocol::result_status::ProjectEvidence,
    explicit_project: Option<&str>,
    default_project: Option<&str>,
) -> bool {
    use crate::protocol::result_status::project_evidence_matches_selector;
    if !project_evidence_matches_selector(evidence, explicit_project) {
        return false;
    }
    let Some(root) = evidence.canonical_root.as_deref().map(Path::new) else {
        return false;
    };
    let mut absolute_seen = false;
    let mut paths_match = true;
    let valid = visit_read_paths(op, &mut args.clone(), |raw| {
        let path = Path::new(raw);
        if classify_read_path(path)? {
            absolute_seen = true;
            paths_match &= relative_to_checkout(path, root).is_some();
        }
        Ok(())
    })
    .is_ok();
    valid
        && paths_match
        && (absolute_seen
            || project_evidence_matches_selector(evidence, explicit_project.or(default_project)))
}

pub(crate) fn admit_relative_read(
    root: &Path,
    authority: &ProjectSourceAuthority,
    relative: &Path,
) -> Result<String, CodeBackendError> {
    use crate::index_lifecycle::{guidance::read_gate, physical_root};

    if crate::paths::is_credential_directory_path(relative)
        || crate::discovery::path_is_hard_scope_excluded(relative)
    {
        return Err(CodeBackendError::refusal(
            "policy_withheld",
            "The path is outside the repository source scope",
        ));
    }
    let path = crate::index_lifecycle::guidance::read_gate::normalize_requested_path(
        &relative.to_string_lossy(),
    );
    let nested = authority
        .with_source_anchor_read(|lease| {
            if !path.is_empty() {
                physical_root::entry_metadata_beneath(lease, relative)?;
                return physical_root::has_nested_repository(lease, relative);
            }
            Ok(false)
        })
        .map_err(|_| {
            CodeBackendError::refusal(
                "invalid_path",
                "The path crosses a link or replaced repository root",
            )
        })?;
    if nested {
        return Err(CodeBackendError::refusal(
            "nested_checkout",
            "The path belongs to a nested checkout",
        ));
    }
    if !path.is_empty() {
        read_gate::resolve_repo_path(root, &path)
            .map_err(|message| CodeBackendError::refusal("invalid_path", message))?;
    }
    authority.verify_physical_root_anchor().map_err(|_| {
        CodeBackendError::refusal("invalid_path", "The repository root was replaced")
    })?;
    Ok(path)
}

pub(crate) fn route_bound_read_paths(
    op: CodeReadOp,
    args: &mut Map<String, Value>,
    root: Option<&Path>,
    authority: Option<&ProjectSourceAuthority>,
) -> Result<(), CodeBackendError> {
    visit_read_paths(op, args, |raw| {
        let path = Path::new(raw);
        if classify_read_path(path)? {
            let relative = root
                .and_then(|root| relative_to_checkout(path, root))
                .ok_or_else(|| {
                    CodeBackendError::refusal(
                        "project_routing",
                        "The absolute path is outside the selected repository",
                    )
                })?;
            let (Some(root), Some(authority)) = (root, authority) else {
                return Err(CodeBackendError::refusal(
                    "project_routing",
                    "The selected repository root could not be verified",
                ));
            };
            *raw = admit_relative_read(root, authority, &relative)?;
        }
        Ok(())
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_checkout_root_alias_preserves_the_unresolved_suffix() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("IndexRoot");
        std::fs::create_dir(&root).unwrap();
        let alias = parent.path().join("indexroot");
        if !alias.is_dir() {
            return;
        }
        let canonical = dunce::canonicalize(root).unwrap();
        assert_eq!(
            relative_to_checkout(&alias, &canonical),
            Some(PathBuf::new())
        );
        let suffix = Path::new("src/missing.rs");
        assert_eq!(
            relative_to_checkout(&alias.join(suffix), &canonical),
            Some(suffix.to_path_buf())
        );
        let other = parent.path().join("OtherRoot");
        std::fs::create_dir(&other).unwrap();
        assert_eq!(
            relative_to_checkout(&alias.join(suffix), &dunce::canonicalize(other).unwrap()),
            None
        );
    }

    #[test]
    fn windows_checkout_root_alias_refuses_a_junction_to_the_selected_checkout() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        let link = parent.path().join("junction");
        assert!(
            crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&root)
                .output()
                .unwrap()
                .status
                .success()
        );
        let canonical = dunce::canonicalize(root).unwrap();
        assert_eq!(dunce::canonicalize(&link).unwrap(), canonical);
        assert_eq!(
            relative_to_checkout(&link.join("src/missing.rs"), &canonical),
            None
        );
    }
}

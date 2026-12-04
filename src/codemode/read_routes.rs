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

pub(crate) fn relative_to_checkout(path: &Path, root: &Path) -> Option<PathBuf> {
    let mut components = dunce::simplified(path).components();
    for root_component in dunce::simplified(root).components() {
        let candidate = components.next()?;
        if candidate != root_component
            && !(cfg!(windows)
                && crate::paths::fold_case(&candidate.as_os_str().to_string_lossy())
                    == crate::paths::fold_case(&root_component.as_os_str().to_string_lossy()))
        {
            return None;
        }
    }
    Some(components.as_path().to_path_buf())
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
    authority
        .with_source_anchor_read(|lease| {
            if !path.is_empty() {
                physical_root::entry_metadata_beneath(lease, relative)?;
                physical_root::refuse_nested_repository(lease, relative)?;
            }
            Ok(())
        })
        .map_err(|_| {
            CodeBackendError::refusal(
                "invalid_path",
                "The path crosses a link, nested checkout, or replaced repository root",
            )
        })?;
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

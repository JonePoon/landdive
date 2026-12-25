//! Lexical path normalization, write-scope boundary checks, and task-level file lock table.
//!
//! On Windows, path comparisons are case-insensitive (`src\Bar.rs` == `SRC/bar.rs`).
//! On non-Windows platforms, path comparisons are case-sensitive.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

/// Lexically normalize a workspace-relative path using forward slashes (`/`).
///
/// - Rejects absolute paths and `..` segments that would escape the workspace root.
/// - Collapses `.` and redundant separators.
/// - Returns `""` for the workspace root itself (`.`).
pub fn normalize_rel_path(path: &Path) -> Result<String, String> {
    let raw = path.to_string_lossy();
    let unified = raw.replace('\\', "/");
    let p = Path::new(&unified);
    let mut stack: Vec<String> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!("不允许绝对路径：{}", path.display()));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(format!("路径越界（试图逃逸工作区根目录）：{}", path.display()));
                }
            }
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if !s.is_empty() {
                    stack.push(s.into_owned());
                }
            }
        }
    }
    Ok(stack.join("/"))
}

fn canonical_cmp_key(norm: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        norm.to_ascii_lowercase()
    } else {
        norm.to_owned()
    }
}

/// Platform-aware comparison key (case-insensitive on Windows, case-sensitive elsewhere).
pub fn scope_cmp_key(norm: &str) -> String {
    canonical_cmp_key(norm, cfg!(windows))
}

/// Check whether `rel` is within any prefix in `scope`, with explicit case-sensitivity control.
///
/// - Empty `scope` means read-only (always returns `false`).
/// - Matching respects path component boundaries (`src/foo` does NOT match `src/foobar.rs`).
/// - An empty normalized scope entry (`""`, i.e. `.`) matches every valid relative path.
pub fn path_in_scope_with_case(rel: &Path, scope: &[PathBuf], case_insensitive: bool) -> bool {
    if scope.is_empty() {
        return false;
    }
    let Ok(rel_norm) = normalize_rel_path(rel) else {
        return false;
    };
    let rel_key = canonical_cmp_key(&rel_norm, case_insensitive);

    for entry in scope {
        let Ok(entry_norm) = normalize_rel_path(entry) else {
            continue;
        };
        if entry_norm.is_empty() {
            return true;
        }
        let entry_key = canonical_cmp_key(&entry_norm, case_insensitive);
        if rel_key == entry_key {
            return true;
        }
        if let Some(rest) = rel_key.strip_prefix(&entry_key)
            && rest.starts_with('/')
        {
            return true;
        }
    }
    false
}

/// Check whether `rel` is within `scope` using the current platform's case sensitivity.
pub fn path_in_scope(rel: &Path, scope: &[PathBuf]) -> bool {
    path_in_scope_with_case(rel, scope, cfg!(windows))
}

/// Returns `true` if two normalized scope keys overlap (either is a component prefix of the other).
fn keys_overlap(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() || a == b {
        return true;
    }
    if let Some(rest) = a.strip_prefix(b)
        && rest.starts_with('/')
    {
        return true;
    }
    if let Some(rest) = b.strip_prefix(a)
        && rest.starts_with('/')
    {
        return true;
    }
    false
}

/// Task-level write-scope lock table preventing concurrent tasks from modifying overlapping paths.
#[derive(Debug, Default)]
pub struct FileLockTable {
    held: Mutex<HashMap<String, Vec<String>>>,
}

impl FileLockTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to acquire exclusive write locks for `write_scope` on behalf of `task_id`.
    ///
    /// - Empty `write_scope` (read-only task) always succeeds without blocking others.
    /// - Re-acquiring for the same `task_id` replaces its lock set atomically.
    /// - Returns `false` if any normalized path in `write_scope` overlaps with another task's locks.
    pub fn try_acquire(&self, task_id: &str, write_scope: &[PathBuf]) -> bool {
        let mut keys = Vec::with_capacity(write_scope.len());
        for p in write_scope {
            match normalize_rel_path(p) {
                Ok(norm) => keys.push(scope_cmp_key(&norm)),
                Err(_) => return false,
            }
        }
        if keys.is_empty() {
            return true;
        }

        let mut guard = self.held.lock().unwrap_or_else(|e| e.into_inner());
        for (other_id, other_keys) in guard.iter() {
            if other_id == task_id {
                continue;
            }
            for k in &keys {
                for ok in other_keys {
                    if keys_overlap(k, ok) {
                        return false;
                    }
                }
            }
        }
        guard.insert(task_id.to_owned(), keys);
        true
    }

    /// Release all write locks held by `task_id`.
    pub fn release(&self, task_id: &str) {
        let mut guard = self.held.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(task_id);
    }

    /// Release all locks held by all tasks (used on `stop()`).
    pub fn release_all(&self) {
        let mut guard = self.held.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// Verify that `task_id` currently holds a lock covering `rel_path`.
    pub fn is_held_by(&self, task_id: &str, rel_path: &Path) -> bool {
        let Ok(norm) = normalize_rel_path(rel_path) else {
            return false;
        };
        let key = scope_cmp_key(&norm);
        let guard = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let Some(keys) = guard.get(task_id) else {
            return false;
        };
        keys.iter().any(|k| {
            k.is_empty()
                || key == *k
                || key
                    .strip_prefix(k.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Return the union of all currently held write scopes (for out-of-scope disk diff checks).
    pub fn active_scope_union(&self) -> Vec<PathBuf> {
        let guard = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for keys in guard.values() {
            for k in keys {
                out.push(PathBuf::from(k));
            }
        }
        out
    }
}

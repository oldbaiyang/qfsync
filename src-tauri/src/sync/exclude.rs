//! 同步排除目录的规范化与匹配。
//!
//! 排除项是「相对同步根目录的子目录路径」（如 `node_modules`、`a/b/c`），
//! 命中后该目录及其所有子内容都不参与同步，也不会触发自动同步。

use std::path::Path;

/// 规范化排除目录列表：去空白、去首尾斜杠、去 `./` 前缀、去重、丢弃空项。
pub fn normalize_excludes(input: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in input {
        let cleaned = raw
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_matches('/')
            .to_string();
        if cleaned.is_empty() {
            continue;
        }
        // 拒绝包含 `..` 的越界路径
        if cleaned.split('/').any(|seg| seg == ".." || seg == ".") {
            continue;
        }
        if !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

/// 判断相对路径 `rel`（文件或目录）是否位于任一被排除目录内。
pub fn is_excluded(rel: &str, excludes: &[String]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    let rel = rel.trim_matches('/');
    excludes.iter().any(|ex| {
        rel == ex
            || (rel.len() > ex.len() && rel.starts_with(ex.as_str()) && rel.as_bytes()[ex.len()] == b'/')
    })
}

/// 判断绝对路径 `path` 是否位于同步根目录 `root` 下的被排除目录内。
///
/// `root` 需为规范化（canonicalize）后的路径，`path` 可为不存在或被删除的路径。
pub fn is_excluded_abs(path: &Path, root: &Path, excludes: &[String]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    let rel = match path.strip_prefix(root) {
        Ok(r) => r.to_path_buf(),
        Err(_) => match path.canonicalize() {
            Ok(c) => match c.strip_prefix(root) {
                Ok(r) => r.to_path_buf(),
                Err(_) => return false,
            },
            Err(_) => return false,
        },
    };
    let rel_str = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/");
    is_excluded(&rel_str, excludes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_excludes() {
        let input = vec![
            "  node_modules ".to_string(),
            "/a/b/".to_string(),
            "./cache".to_string(),
            "a\\b\\c".to_string(),
            "node_modules".to_string(),
            "".to_string(),
            "/".to_string(),
            "../escape".to_string(),
            "a/../b".to_string(),
        ];
        assert_eq!(
            normalize_excludes(&input),
            vec!["node_modules", "a/b", "cache", "a/b/c"]
        );
    }

    #[test]
    fn test_is_excluded() {
        let ex = vec!["node_modules".to_string(), "a/b".to_string()];
        // 目录本身与子内容都排除
        assert!(is_excluded("node_modules", &ex));
        assert!(is_excluded("node_modules/pkg/index.js", &ex));
        assert!(is_excluded("a/b", &ex));
        assert!(is_excluded("a/b/c.txt", &ex));
        // 前缀相同但不是子目录 → 不排除
        assert!(!is_excluded("node_modules2", &ex));
        assert!(!is_excluded("node_modules2/x", &ex));
        assert!(!is_excluded("a/bc", &ex));
        assert!(!is_excluded("a", &ex));
        assert!(!is_excluded("other.txt", &ex));
        // 空排除表
        assert!(!is_excluded("node_modules", &[]));
    }

    #[test]
    fn test_is_excluded_abs() {
        let root = std::env::temp_dir().join(format!("qfsync-ex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("skip/sub")).unwrap();
        let root = root.canonicalize().unwrap();
        let ex = vec!["skip".to_string()];

        assert!(is_excluded_abs(&root.join("skip"), &root, &ex));
        assert!(is_excluded_abs(&root.join("skip/sub/a.txt"), &root, &ex));
        assert!(!is_excluded_abs(&root.join("keep/a.txt"), &root, &ex));
        assert!(!is_excluded_abs(&root.join("skip2/a.txt"), &root, &ex));

        std::fs::remove_dir_all(&root).ok();
    }
}

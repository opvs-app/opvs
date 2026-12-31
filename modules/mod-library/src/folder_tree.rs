use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::indexer::{clean_path_string, path_key, IndexedFile};

/// Плоская видимая строка дерева папок для сайдбара Библиотеки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTreeNode {
    pub key: String,
    pub path: String,
    pub name: String,
    pub depth: u32,
    pub file_count: usize,
    pub has_children: bool,
    pub expanded: bool,
}

/// Проверяет, лежит ли файл `file_path` внутри папки `folder_key` (на любом уровне вложенности),
/// строго по границе разделителя пути (`F:\Music` не совпадёт с `F:\Music2`).
pub fn path_is_in_folder(file_path: &str, folder_key: &str) -> bool {
    let fk = path_key(folder_key);
    let norm = fk.trim_end_matches(['\\', '/']);
    let file_k = path_key(file_path);

    if norm.is_empty() {
        return file_k.starts_with('/') || file_k.starts_with('\\');
    }

    match file_k.strip_prefix(norm) {
        Some(rest) => rest.starts_with('\\') || rest.starts_with('/'),
        None => false,
    }
}

fn canonical_dir_key(path_str: &str) -> String {
    let key = path_key(path_str);
    let trimmed = key.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return key;
    }
    #[cfg(windows)]
    {
        // Для корня диска вроде `f:` сохраняем обратный слэш `f:\`
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            return format!("{trimmed}\\");
        }
    }
    trimmed.to_string()
}

fn dir_display_name(path: &Path, fallback: &str) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

struct TreeEntry {
    key: String,
    path: String,
    name: String,
    file_count: usize,
    children: Vec<String>,
    children_set: HashSet<String>,
}

/// Строит плоский список видимых папок строго по проиндексированным в памяти путям
/// (0 обращений к диску) отдельно для аудио (`only_audio = true`) или видео (`false`).
pub fn build_tree(
    configured_roots: &[PathBuf],
    items: &[IndexedFile],
    only_audio: bool,
    expanded_keys: &HashSet<String>,
) -> Vec<FolderTreeNode> {
    let mut roots_meta: Vec<(String, String, String)> = configured_roots
        .iter()
        .map(|p| {
            let clean = clean_path_string(p);
            let key = canonical_dir_key(&clean);
            let name = dir_display_name(p, &clean);
            (key, clean, name)
        })
        .collect();
    // Сортируем корни от самых длинных к коротким, чтобы вложенный корень имел приоритет
    roots_meta.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut nodes: HashMap<String, TreeEntry> = HashMap::new();
    let mut root_keys: Vec<String> = Vec::new();
    let mut root_keys_set: HashSet<String> = HashSet::new();

    for item in items {
        if item.is_audio != only_audio {
            continue;
        }
        let Some(dir_path) = Path::new(&item.path).parent() else {
            continue;
        };
        let dir_clean = clean_path_string(dir_path);
        if dir_clean.is_empty() {
            continue;
        }
        let dir_key = canonical_dir_key(&dir_clean);

        // Ищем наиболее специфичный настроенный корень, содержащий этот файл
        let matched_root = roots_meta
            .iter()
            .find(|(rkey, _, _)| dir_key == *rkey || path_is_in_folder(&item.path, rkey));

        let (root_key, root_clean, root_name, rel_chain) =
            if let Some((rkey, rclean, rname)) = matched_root {
                let mut chain: Vec<(String, String, String)> = Vec::new();
                let mut cur = dir_path;
                loop {
                    let cur_clean = clean_path_string(cur);
                    let cur_key = canonical_dir_key(&cur_clean);
                    if cur_key == *rkey {
                        break;
                    }
                    let cur_name = dir_display_name(cur, &cur_clean);
                    chain.push((cur_key, cur_clean, cur_name));
                    match cur.parent() {
                        Some(p) if p != cur => cur = p,
                        _ => break,
                    }
                }
                chain.reverse();
                (rkey.clone(), rclean.clone(), rname.clone(), chain)
            } else {
                let name = dir_display_name(dir_path, &dir_clean);
                (dir_key, dir_clean, name, Vec::new())
            };

        if root_keys_set.insert(root_key.clone()) {
            root_keys.push(root_key.clone());
        }

        let root_entry = nodes.entry(root_key.clone()).or_insert_with(|| TreeEntry {
            key: root_key.clone(),
            path: root_clean,
            name: root_name,
            file_count: 0,
            children: Vec::new(),
            children_set: HashSet::new(),
        });
        root_entry.file_count += 1;

        let mut parent_key = root_key;
        for (ckey, cpath, cname) in rel_chain {
            if let Some(parent) = nodes.get_mut(&parent_key) {
                if parent.children_set.insert(ckey.clone()) {
                    parent.children.push(ckey.clone());
                }
            }
            let child_entry = nodes.entry(ckey.clone()).or_insert_with(|| TreeEntry {
                key: ckey.clone(),
                path: cpath,
                name: cname,
                file_count: 0,
                children: Vec::new(),
                children_set: HashSet::new(),
            });
            child_entry.file_count += 1;
            parent_key = ckey;
        }
    }

    sort_keys_by_name(&mut root_keys, &nodes);

    let mut out = Vec::new();
    for rk in root_keys {
        collect_visible(&rk, 0, &nodes, expanded_keys, &mut out);
    }
    out
}

fn sort_keys_by_name(keys: &mut [String], nodes: &HashMap<String, TreeEntry>) {
    keys.sort_by(|a, b| {
        let na = nodes.get(a).map(|n| n.name.as_str()).unwrap_or("");
        let nb = nodes.get(b).map(|n| n.name.as_str()).unwrap_or("");
        na.to_lowercase()
            .cmp(&nb.to_lowercase())
            .then_with(|| na.cmp(nb))
    });
}

fn collect_visible(
    key: &str,
    depth: u32,
    nodes: &HashMap<String, TreeEntry>,
    expanded_keys: &HashSet<String>,
    out: &mut Vec<FolderTreeNode>,
) {
    let Some(entry) = nodes.get(key) else {
        return;
    };
    let has_children = !entry.children.is_empty();
    let expanded = has_children && expanded_keys.contains(&entry.key);

    out.push(FolderTreeNode {
        key: entry.key.clone(),
        path: entry.path.clone(),
        name: entry.name.clone(),
        depth,
        file_count: entry.file_count,
        has_children,
        expanded,
    });

    if expanded {
        let mut child_keys = entry.children.clone();
        sort_keys_by_name(&mut child_keys, nodes);
        for ck in child_keys {
            collect_visible(&ck, depth + 1, nodes, expanded_keys, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(path: &str, is_audio: bool) -> IndexedFile {
        IndexedFile {
            path: path.into(),
            title: path.into(),
            artist: String::new(),
            album: String::new(),
            folder: String::new(),
            ext: if is_audio {
                "FLAC".into()
            } else {
                "MKV".into()
            },
            is_audio,
            duration_sec: 0.0,
            size_bytes: 1,
            modified_unix: 1,
            search_blob: String::new(),
        }
    }

    #[test]
    fn path_is_in_folder_respects_directory_boundary() {
        assert!(path_is_in_folder(r"F:\Music\Metal\01.flac", r"F:\Music"));
        assert!(path_is_in_folder(r"F:\Music\01.flac", r"f:\music\"));
        assert!(!path_is_in_folder(r"F:\Music2\01.flac", r"F:\Music"));
        assert!(path_is_in_folder(r"F:\01.flac", r"F:\"));
    }

    #[test]
    fn build_tree_separates_audio_and_video_with_recursive_counts() {
        let roots = vec![PathBuf::from(r"F:\Media")];
        let items = vec![
            mk(r"F:\Media\Music\Metal\ObZen\01.flac", true),
            mk(r"F:\Media\Music\Metal\ObZen\02.flac", true),
            mk(r"F:\Media\Music\Ambient\01.flac", true),
            mk(r"F:\Media\Anime\HxH\E01.mkv", false),
        ];

        // Свёрнуто — видим только корень с общим счётчиком аудио
        let collapsed = build_tree(&roots, &items, true, &HashSet::new());
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].name, "Media");
        assert_eq!(collapsed[0].file_count, 3);
        assert!(collapsed[0].has_children);
        assert!(!collapsed[0].expanded);

        // Раскрываем Media -> Music -> Metal
        let mut exp = HashSet::new();
        exp.insert(canonical_dir_key(r"F:\Media"));
        exp.insert(canonical_dir_key(r"F:\Media\Music"));
        exp.insert(canonical_dir_key(r"F:\Media\Music\Metal"));

        let expanded = build_tree(&roots, &items, true, &exp);
        let names: Vec<(&str, u32, usize)> = expanded
            .iter()
            .map(|n| (n.name.as_str(), n.depth, n.file_count))
            .collect();
        assert_eq!(
            names,
            vec![
                ("Media", 0, 3),
                ("Music", 1, 3),
                ("Ambient", 2, 1),
                ("Metal", 2, 2),
                ("ObZen", 3, 2),
            ]
        );
        // В аудио-дереве папки Anime быть не должно
        assert!(!expanded.iter().any(|n| n.name == "Anime"));

        // А в видео-дереве только ветка Anime
        let mut vid_exp = HashSet::new();
        vid_exp.insert(canonical_dir_key(r"F:\Media"));
        vid_exp.insert(canonical_dir_key(r"F:\Media\Anime"));
        let vid = build_tree(&roots, &items, false, &vid_exp);
        let vid_names: Vec<(&str, u32, usize)> = vid
            .iter()
            .map(|n| (n.name.as_str(), n.depth, n.file_count))
            .collect();
        assert_eq!(
            vid_names,
            vec![("Media", 0, 1), ("Anime", 1, 1), ("HxH", 2, 1)]
        );
    }

    #[test]
    fn build_tree_handles_nested_roots_without_duplication() {
        let roots = vec![
            PathBuf::from(r"F:\Media"),
            PathBuf::from(r"F:\Media\Lossless"),
        ];
        let items = vec![
            mk(r"F:\Media\Lossless\Album\01.flac", true),
            mk(r"F:\Media\Single\02.flac", true),
        ];

        let tree = build_tree(&roots, &items, true, &HashSet::new());
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].name, "Lossless");
        assert_eq!(tree[0].file_count, 1);
        assert_eq!(tree[1].name, "Media");
        assert_eq!(tree[1].file_count, 1);
    }
}

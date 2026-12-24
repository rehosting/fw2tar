//! The names in a filesystem, without its files on disk. Mount points and links
//! are looked up here, so nothing in a firmware image can lead out of it.

use std::collections::BTreeMap;
use std::ops::Bound;

/// More links than this on the way to one path is a loop. Same limit as Linux.
const MAX_LINKS: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Dir,
    Link(Vec<u8>),
    Other,
}

/// Paths are bytes without a leading or trailing slash; the root is empty.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    nodes: BTreeMap<Vec<u8>, Node>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// It exists, at this path, and is not a link.
    Found(Vec<u8>),
    /// It does not exist. Its nearest existing directory does; this is where it would be.
    Missing(Vec<u8>),
    /// A file is in the way, or links go in a circle.
    Blocked,
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else if name.is_empty() {
        dir.to_vec()
    } else {
        [dir, b"/", name].concat()
    }
}

/// The directory a path is in, or `None` for the root.
pub fn parent(path: &[u8]) -> Option<&[u8]> {
    if path.is_empty() {
        return None;
    }
    let end = path.iter().rposition(|&b| b == b'/').unwrap_or(0);
    Some(&path[..end])
}

/// `path` without `./`, double and trailing slashes. `None` if it has a `..`.
pub fn clean(path: &[u8]) -> Option<Vec<u8>> {
    let parts: Vec<&[u8]> = path
        .split(|&b| b == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .collect();
    (!parts.contains(&b"..".as_slice())).then(|| parts.join(&b'/'))
}

impl Tree {
    pub fn insert(&mut self, path: Vec<u8>, node: Node) {
        self.nodes.insert(path, node);
    }

    pub fn get(&self, path: &[u8]) -> Option<&Node> {
        self.nodes.get(path)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Vec<u8>, &Node)> {
        self.nodes.iter()
    }

    pub fn is_dir(&self, path: &[u8]) -> bool {
        path.is_empty() || matches!(self.nodes.get(path), Some(Node::Dir))
    }

    /// Everything below `dir`, not `dir` itself.
    pub fn below<'a>(&'a self, dir: &[u8]) -> impl Iterator<Item = (&'a Vec<u8>, &'a Node)> + 'a {
        let prefix = if dir.is_empty() {
            Vec::new()
        } else {
            [dir, b"/"].concat()
        };
        let start = prefix.clone();
        self.nodes
            .range::<[u8], _>((Bound::Included(start.as_slice()), Bound::Unbounded))
            .take_while(move |(path, _)| path.starts_with(&prefix))
            .filter(|(path, _)| !path.is_empty())
    }

    /// Everything below `dir` that is not a directory.
    pub fn files_below(&self, dir: &[u8]) -> usize {
        self.below(dir)
            .filter(|(_, node)| **node != Node::Dir)
            .count()
    }

    pub fn remove_below(&mut self, dir: &[u8]) {
        let paths: Vec<Vec<u8>> = self.below(dir).map(|(path, _)| path.clone()).collect();
        for path in paths {
            self.nodes.remove(&path);
        }
    }

    /// Follow `path` as the device would with this tree as its root: `..` stops
    /// at the root, and absolute links start there again.
    pub fn lookup(&self, path: &[u8]) -> Lookup {
        let split = |path: &[u8]| -> Vec<Vec<u8>> {
            let parts = path.split(|&b| b == b'/').map(<[u8]>::to_vec);
            parts.rev().collect() // the next part is the last one
        };
        let mut todo = split(path);
        let mut at: Vec<u8> = Vec::new();
        let mut links = 0;
        while let Some(part) = todo.pop() {
            if part.is_empty() || part == b"." {
                continue;
            }
            if part == b".." {
                at = parent(&at).unwrap_or_default().to_vec();
                continue;
            }
            let next = join(&at, &part);
            match self.nodes.get(&next) {
                Some(Node::Dir) => at = next,
                Some(Node::Other) => {
                    let last = todo.iter().all(|part| part.is_empty() || part == b".");
                    return if last {
                        Lookup::Found(next)
                    } else {
                        Lookup::Blocked
                    };
                }
                Some(Node::Link(target)) => {
                    links += 1;
                    if links > MAX_LINKS {
                        return Lookup::Blocked;
                    }
                    if target.first() == Some(&b'/') {
                        at.clear();
                    }
                    todo.extend(split(target));
                }
                None => {
                    // What does not exist has no links in it.
                    let mut missing = next;
                    while let Some(part) = todo.pop() {
                        match part.as_slice() {
                            b"" | b"." => {}
                            b".." => return Lookup::Blocked,
                            _ => missing = join(&missing, &part),
                        }
                    }
                    return Lookup::Missing(missing);
                }
            }
        }
        Lookup::Found(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(entries: &[(&str, Node)]) -> Tree {
        let mut tree = Tree::default();
        for (path, node) in entries {
            tree.insert(path.as_bytes().to_vec(), node.clone());
        }
        tree
    }

    fn link(target: &str) -> Node {
        Node::Link(target.into())
    }

    #[test]
    fn links_stay_inside_the_tree() {
        let tree = tree(&[
            ("mnt", Node::Dir),
            ("mnt/opt", Node::Dir),
            ("opt", link("/mnt/opt")),
            ("up", link("../../../../mnt")),
            ("gone", link("/tmp/gone")),
            ("loop", link("loop")),
            ("file", Node::Other),
        ]);
        let found = |path: &str| Lookup::Found(path.into());
        assert_eq!(tree.lookup(b"/opt"), found("mnt/opt"));
        assert_eq!(tree.lookup(b"/up/opt/"), found("mnt/opt"));
        assert_eq!(tree.lookup(b"/../../mnt"), found("mnt"));
        assert_eq!(tree.lookup(b"/"), found(""));
        assert_eq!(tree.lookup(b"/file"), found("file"));
        assert_eq!(
            tree.lookup(b"/gone/x"),
            Lookup::Missing("tmp/gone/x".into())
        );
        assert_eq!(tree.lookup(b"/loop"), Lookup::Blocked);
        assert_eq!(tree.lookup(b"/file/x"), Lookup::Blocked);
        assert_eq!(tree.lookup(b"/no/../mnt"), Lookup::Blocked);
    }

    #[test]
    fn below_does_not_take_names_that_only_start_the_same() {
        let tree = tree(&[
            ("opt", Node::Dir),
            ("opt-old", Node::Other),
            ("opt/a", Node::Other),
            ("opt/b", Node::Dir),
        ]);
        assert_eq!(tree.files_below(b"opt"), 1);
        assert_eq!(tree.files_below(b""), 2);
    }

    #[test]
    fn unclean_paths_are_refused_or_cleaned() {
        assert_eq!(clean(b".//a/./b/"), Some(b"a/b".to_vec()));
        assert_eq!(clean(b"./"), Some(Vec::new()));
        assert_eq!(clean(b"a/../../b"), None);
    }
}

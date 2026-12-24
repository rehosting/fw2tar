//! A small bounds-checked reader for flattened device trees. FIT images use
//! the same format.

pub const MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];

const MAX_NODES: usize = 50_000;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Default)]
pub struct Node<'a> {
    pub name: String,
    props: Vec<(&'a [u8], &'a [u8])>,
    pub children: Vec<Node<'a>>,
}

impl<'a> Node<'a> {
    pub fn child(&self, name: &str) -> Option<&Node<'a>> {
        self.children.iter().find(|child| child.name == name)
    }

    pub fn prop(&self, name: &str) -> Option<&'a [u8]> {
        self.props
            .iter()
            .find(|(key, _)| *key == name.as_bytes())
            .map(|(_, value)| *value)
    }

    pub fn strings(&self, name: &str) -> Vec<String> {
        let value = self.prop(name).unwrap_or_default();
        value
            .split(|&byte| byte == 0)
            .filter(|text| !text.is_empty())
            .map(|text| String::from_utf8_lossy(text).into_owned())
            .collect()
    }

    pub fn string(&self, name: &str) -> Option<String> {
        self.strings(name).into_iter().next()
    }

    /// A number of one or two cells, such as a load address.
    pub fn number(&self, name: &str) -> Option<u64> {
        let value = self.prop(name)?;
        matches!(value.len(), 4 | 8)
            .then(|| value.iter().fold(0, |n, &byte| n << 8 | u64::from(byte)))
    }
}

fn be32(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().unwrap()) as usize)
}

fn c_string(data: &[u8], at: usize) -> Option<&[u8]> {
    let rest = data.get(at..)?;
    let end = rest.iter().take(1024).position(|&byte| byte == 0)?;
    Some(&rest[..end])
}

/// Parse the tree at the start of `data`. Returns its root and total size, or
/// `None` if anything about it is wrong.
pub fn parse(data: &[u8]) -> Option<(Node<'_>, usize)> {
    if !data.starts_with(&MAGIC) {
        return None;
    }
    let total = be32(data, 4)?;
    let (mut pos, strings) = (be32(data, 8)?, be32(data, 12)?);
    let (version, compatible) = (be32(data, 20)?, be32(data, 24)?);
    if !(2..=32).contains(&version) || !(1..=17).contains(&compatible) || total < 40 {
        return None;
    }
    let tree = data.get(..total)?;

    // The nodes from the root down to the one being read.
    let mut open: Vec<Node> = Vec::new();
    let mut nodes = 0;
    loop {
        let token = be32(tree, pos)?;
        pos += 4;
        match token {
            1 => {
                let name = c_string(tree, pos)?;
                pos = (pos + name.len() + 4) & !3;
                nodes += 1;
                if nodes > MAX_NODES || open.len() >= MAX_DEPTH {
                    return None;
                }
                open.push(Node {
                    name: String::from_utf8_lossy(name).into_owned(),
                    ..Node::default()
                });
            }
            2 => {
                let node = open.pop()?;
                match open.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => return Some((node, total)),
                }
            }
            3 => {
                let (size, name) = (be32(tree, pos)?, be32(tree, pos + 4)?);
                pos += 8;
                let value = tree.get(pos..pos.checked_add(size)?)?;
                let name = c_string(tree, strings.checked_add(name)?)?;
                open.last_mut()?.props.push((name, value));
                pos = (pos + size + 3) & !3;
            }
            4 => {}
            _ => return None,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds trees for the tests: `(path-less) name, properties, children`.
    pub struct Spec<'a>(pub &'a str, pub Vec<(&'a str, Vec<u8>)>, pub Vec<Spec<'a>>);

    pub fn build(root: &Spec) -> Vec<u8> {
        fn pad(out: &mut Vec<u8>) {
            out.resize(out.len().next_multiple_of(4), 0);
        }
        fn emit(node: &Spec, body: &mut Vec<u8>, strings: &mut Vec<u8>) {
            body.extend(1u32.to_be_bytes());
            body.extend(node.0.as_bytes());
            body.push(0);
            pad(body);
            for (name, value) in &node.1 {
                body.extend(3u32.to_be_bytes());
                body.extend((value.len() as u32).to_be_bytes());
                body.extend((strings.len() as u32).to_be_bytes());
                strings.extend(name.as_bytes());
                strings.push(0);
                body.extend(value);
                pad(body);
            }
            for child in &node.2 {
                emit(child, body, strings);
            }
            body.extend(2u32.to_be_bytes());
        }

        let (mut body, mut strings) = (Vec::new(), Vec::new());
        emit(root, &mut body, &mut strings);
        body.extend(9u32.to_be_bytes());

        let header = 40 + 16;
        let total = header + body.len() + strings.len();
        let mut out = MAGIC.to_vec();
        for field in [total, header, header + body.len(), 40, 17, 16, 0] {
            out.extend((field as u32).to_be_bytes());
        }
        out.extend((strings.len() as u32).to_be_bytes());
        out.extend((body.len() as u32).to_be_bytes());
        out.extend([0; 16]);
        out.extend(body);
        out.extend(strings);
        out
    }

    pub fn board(compatible: &str) -> Vec<u8> {
        build(&Spec(
            "",
            vec![
                ("model", format!("Board {compatible}\0").into_bytes()),
                ("compatible", format!("{compatible}\0").into_bytes()),
            ],
            vec![Spec(
                "chosen",
                vec![("bootargs", b"console=ttyS0\0".to_vec())],
                vec![],
            )],
        ))
    }

    #[test]
    fn reads_what_it_wrote() {
        let blob = board("example,board");
        let (root, size) = parse(&blob).unwrap();
        assert_eq!(size, blob.len());
        assert_eq!(root.strings("compatible"), ["example,board"]);
        let chosen = root.child("chosen").unwrap();
        assert_eq!(chosen.string("bootargs").unwrap(), "console=ttyS0");
    }

    #[test]
    fn damaged_trees_do_not_panic() {
        let blob = board("example,board");
        for at in 0..blob.len() {
            assert!(parse(&blob[..at]).is_none());
            for value in [0, 1, 0x7f, 0xff] {
                let mut damaged = blob.clone();
                damaged[at] = value;
                parse(&damaged);
            }
        }
    }

    #[test]
    fn deep_nesting_is_refused() {
        let mut spec = Spec("n", vec![], vec![]);
        for _ in 0..MAX_DEPTH {
            spec = Spec("n", vec![], vec![spec]);
        }
        assert!(parse(&build(&spec)).is_none());
    }
}

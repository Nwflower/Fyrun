use fyrun_machine_arm64::platform::parse_header;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct FdtNode {
    pub name: String,
    pub props: BTreeMap<String, Vec<u8>>,
    pub children: Vec<FdtNode>,
}

impl FdtNode {
    pub fn find(&self, name: &str) -> Option<&FdtNode> {
        for child in &self.children {
            if child.name == name {
                return Some(child);
            }
            if let Some(found) = child.find(name) {
                return Some(found);
            }
        }
        None
    }
    pub fn cells(&self, name: &str) -> Option<Vec<u32>> {
        let bytes = self.props.get(name)?;
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        Some(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_be_bytes(*c))
                .collect(),
        )
    }
    pub fn string(&self, name: &str) -> Option<&str> {
        let bytes = self.props.get(name)?;
        let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
        std::str::from_utf8(trimmed).ok()
    }
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

pub fn parse_fdt(bytes: &[u8]) -> FdtNode {
    let header = parse_header(bytes).unwrap();
    let struct_start = header.off_dt_struct as usize;
    let struct_end = struct_start + header.size_dt_struct as usize;
    let strings_start = header.off_dt_strings as usize;
    let strings_end = strings_start + header.size_dt_strings as usize;
    let strings = &bytes[strings_start..strings_end];
    let mut stack: Vec<FdtNode> = Vec::new();
    let mut root: Option<FdtNode> = None;
    let mut pos = struct_start;
    while pos + 4 <= struct_end {
        let token = be32(bytes, pos);
        pos += 4;
        match token {
            1 => {
                let end = pos + bytes[pos..struct_end].iter().position(|&b| b == 0).unwrap();
                let name = String::from_utf8(bytes[pos..end].to_vec()).unwrap();
                pos = align4(end + 1);
                stack.push(FdtNode {
                    name,
                    ..FdtNode::default()
                });
            }
            2 => {
                let node = stack.pop().unwrap();
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            3 => {
                let len = be32(bytes, pos) as usize;
                let nameoff = be32(bytes, pos + 4) as usize;
                pos += 8;
                let name_end = nameoff + strings[nameoff..].iter().position(|&b| b == 0).unwrap();
                let name = String::from_utf8(strings[nameoff..name_end].to_vec()).unwrap();
                let data = bytes[pos..pos + len].to_vec();
                pos = align4(pos + len);
                stack.last_mut().unwrap().props.insert(name, data);
            }
            9 => break,
            other => panic!("unexpected FDT token {other}"),
        }
    }
    root.unwrap()
}

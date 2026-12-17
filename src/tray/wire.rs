//! Small, bounded D-Bus wire parser for the tray properties and DBusMenu
//! payloads we need. Parsing directly from the message body avoids building
//! `OwnedValue` trees for large ARGB32 icon pixmaps.

use std::sync::Arc;

pub(crate) const MAX_PIXMAP_DIM: u32 = 512;
pub(crate) const MAX_STORED_PIXMAP_DIM: u32 = 64;
const MAX_PIXMAP_ENTRIES: usize = 16;
pub(crate) const MAX_MENU_DEPTH: u8 = 8;
pub(crate) const MAX_MENU_NODES: usize = 500;
pub(crate) const MAX_LABEL_CHARS: usize = 256;
pub(crate) const MAX_TITLE_CHARS: usize = 512;
pub(crate) const MAX_TOOLTIP_CHARS: usize = 512;
const MAX_ID_CHARS: usize = 256;
const MAX_PATH_CHARS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pixmap {
    pub width: u32,
    pub height: u32,
    /// RGBA8, converted from the SNI ARGB32 network-byte-order format.
    pub pixels: Arc<[u8]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tooltip {
    pub title: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SniProps {
    pub id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub icon_name: Option<String>,
    pub attention_icon_name: Option<String>,
    pub icon_pixmap: Option<Pixmap>,
    pub attention_icon_pixmap: Option<Pixmap>,
    pub tooltip: Option<Tooltip>,
    pub item_is_menu: bool,
    pub menu_path: Option<String>,
}

impl SniProps {
    pub fn has_data(&self) -> bool {
        self.id.is_some()
            || self.title.is_some()
            || self.status.is_some()
            || self.icon_name.is_some()
            || self.attention_icon_name.is_some()
            || self.icon_pixmap.is_some()
            || self.attention_icon_pixmap.is_some()
            || self.tooltip.is_some()
            || self.item_is_menu
            || self.menu_path.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToggleType {
    Checkmark,
    Radio,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuNode {
    pub id: i32,
    pub label: Option<String>,
    pub enabled: bool,
    pub visible: bool,
    pub is_separator: bool,
    pub toggle_type: Option<ToggleType>,
    pub toggle_state: i32,
    pub has_submenu: bool,
    pub children: Vec<MenuNode>,
}

impl Default for MenuNode {
    fn default() -> Self {
        Self {
            id: 0,
            label: None,
            enabled: true,
            visible: true,
            is_separator: false,
            toggle_type: None,
            toggle_state: 0,
            has_submenu: false,
            children: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuTree {
    pub revision: u32,
    pub root: MenuNode,
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
    big: bool,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8], big: bool) -> Self {
        Self { data, pos: 0, big }
    }

    fn align(&mut self, n: usize) -> Option<()> {
        if n <= 1 {
            return Some(());
        }
        let rem = self.pos % n;
        if rem != 0 {
            self.pos = self.pos.checked_add(n - rem)?;
        }
        if self.pos <= self.data.len() {
            Some(())
        } else {
            None
        }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn u32(&mut self) -> Option<u32> {
        self.align(4)?;
        let b = self.take(4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Some(if self.big {
            u32::from_be_bytes(a)
        } else {
            u32::from_le_bytes(a)
        })
    }

    fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    fn bool(&mut self) -> Option<bool> {
        Some(self.u32()? != 0)
    }

    fn string_raw(&mut self) -> Option<&'a [u8]> {
        self.align(4)?;
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.take(1)?;
        if nul != [0] {
            return None;
        }
        Some(bytes)
    }

    fn string_max(&mut self, max_chars: usize) -> Option<String> {
        let bytes = self.string_raw()?;
        let s = String::from_utf8_lossy(bytes);
        if s.chars().count() <= max_chars && bytes.len() <= max_chars.saturating_mul(4) {
            return Some(s.into_owned());
        }
        Some(s.chars().take(max_chars).collect())
    }

    fn signature_str(&mut self) -> Option<String> {
        let len = self.u8()? as usize;
        let bytes = self.take(len)?;
        let nul = self.take(1)?;
        if nul != [0] {
            return None;
        }
        std::str::from_utf8(bytes).ok().map(str::to_string)
    }

    fn skip_one(&mut self, sig: &[u8]) -> Option<()> {
        let first = *sig.first()?;
        match first {
            b'y' => {
                self.take(1)?;
                Some(())
            }
            b'b' => {
                self.align(4)?;
                self.take(4)?;
                Some(())
            }
            b'n' | b'q' => {
                self.align(2)?;
                self.take(2)?;
                Some(())
            }
            b'i' | b'u' | b'h' => {
                self.align(4)?;
                self.take(4)?;
                Some(())
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                self.take(8)?;
                Some(())
            }
            b's' | b'o' => {
                self.string_raw()?;
                Some(())
            }
            b'g' => {
                self.signature_str()?;
                Some(())
            }
            b'a' => {
                self.align(4)?;
                let len = self.u32()? as usize;
                let elem = &sig[1..];
                let elem_len = type_len(elem)?;
                if elem_len != elem.len() {
                    return None;
                }
                let align = align_of(elem)?;
                self.align(align)?;
                let end = self.pos.checked_add(len)?;
                if end > self.data.len() {
                    return None;
                }
                if fixed_basic_size(elem).is_some() {
                    self.pos = end;
                } else {
                    while self.pos < end {
                        let before = self.pos;
                        self.skip_one(elem)?;
                        if self.pos <= before || self.pos > end {
                            return None;
                        }
                    }
                    if self.pos != end {
                        return None;
                    }
                }
                Some(())
            }
            b'(' | b'{' => {
                self.align(8)?;
                let close = if first == b'(' { b')' } else { b'}' };
                let mut i = 1;
                while *sig.get(i)? != close {
                    let l = type_len(&sig[i..])?;
                    self.skip_one(&sig[i..i + l])?;
                    i += l;
                }
                Some(())
            }
            b'v' => {
                let vsig = self.signature_str()?;
                let vb = vsig.as_bytes();
                if type_len(vb) != Some(vb.len()) {
                    return None;
                }
                self.align(align_of(vb)?)?;
                self.skip_one(vb)
            }
            _ => None,
        }
    }
}

fn type_len(sig: &[u8]) -> Option<usize> {
    match *sig.first()? {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'h' | b'x' | b't' | b'd' | b's' | b'o'
        | b'g' | b'v' => Some(1),
        b'a' => Some(1 + type_len(&sig[1..])?),
        b'(' | b'{' => {
            let close = if sig[0] == b'(' { b')' } else { b'}' };
            let mut i = 1;
            loop {
                if *sig.get(i)? == close {
                    return Some(i + 1);
                }
                i += type_len(&sig[i..])?;
            }
        }
        _ => None,
    }
}

fn align_of(sig: &[u8]) -> Option<usize> {
    match *sig.first()? {
        b'y' | b'g' | b'v' => Some(1),
        b'n' | b'q' => Some(2),
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => Some(4),
        b'x' | b't' | b'd' => Some(8),
        b'(' | b'{' => Some(8),
        _ => None,
    }
}

fn fixed_basic_size(sig: &[u8]) -> Option<usize> {
    match *sig.first()? {
        b'y' => Some(1),
        b'n' | b'q' => Some(2),
        b'b' | b'i' | b'u' | b'h' => Some(4),
        b'x' | b't' | b'd' => Some(8),
        _ => None,
    }
}

fn scaled_dims(w: u32, h: u32) -> (u32, u32) {
    let max = MAX_STORED_PIXMAP_DIM;
    if w <= max && h <= max {
        return (w, h);
    }
    if w >= h {
        let dh = ((h as u64 * max as u64) / w as u64).max(1) as u32;
        (max, dh)
    } else {
        let dw = ((w as u64 * max as u64) / h as u64).max(1) as u32;
        (dw, max)
    }
}

/// Parse an `a(iiay)`/`a(uuay)` array at the cursor and keep the single
/// largest valid pixmap, downsampled and converted to RGBA.
fn parse_pixmap_array(c: &mut Cursor<'_>) -> Option<Pixmap> {
    c.align(4)?;
    let total = c.u32()? as usize;
    c.align(8)?;
    let end = c.pos.checked_add(total)?;
    if end > c.data.len() {
        return None;
    }
    let mut best: Option<(u32, u32, &[u8])> = None;
    let mut count = 0usize;
    while c.pos < end {
        if count >= MAX_PIXMAP_ENTRIES {
            c.pos = end;
            break;
        }
        c.align(8)?;
        if c.pos >= end {
            c.pos = end;
            break;
        }
        let w = c.u32()?;
        let h = c.u32()?;
        let len = c.u32()? as usize;
        let pixels = c.take(len)?;
        if c.pos > end {
            return None;
        }
        count += 1;
        if w == 0 || h == 0 || w > MAX_PIXMAP_DIM || h > MAX_PIXMAP_DIM {
            continue;
        }
        let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if pixels.len() != expected {
            continue;
        }
        let area = w as u64 * h as u64;
        if best.is_none_or(|(bw, bh, _)| area >= bw as u64 * bh as u64) {
            best = Some((w, h, pixels));
        }
    }
    if c.pos != end {
        c.pos = end;
    }
    let (w, h, src) = best?;
    let (dw, dh) = scaled_dims(w, h);
    let mut out = Vec::with_capacity(dw as usize * dh as usize * 4);
    for dy in 0..dh {
        let sy = (dy as u64 * h as u64 / dh as u64) as usize;
        for dx in 0..dw {
            let sx = (dx as u64 * w as u64 / dw as u64) as usize;
            let base = (sy * w as usize + sx) * 4;
            let px = src.get(base..base + 4)?;
            // SNI pixmaps are ARGB32 in network byte order: [A, R, G, B].
            out.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
        }
    }
    Some(Pixmap {
        width: dw,
        height: dh,
        pixels: Arc::from(out.into_boxed_slice()),
    })
}

fn skip_array_with_elem_align(c: &mut Cursor<'_>, elem_align: usize) -> Option<()> {
    c.align(4)?;
    let len = c.u32()? as usize;
    c.align(elem_align)?;
    let end = c.pos.checked_add(len)?;
    if end > c.data.len() {
        return None;
    }
    c.pos = end;
    Some(())
}

pub(crate) fn parse_sni_properties_all(data: &[u8], big: bool) -> Option<SniProps> {
    let mut c = Cursor::new(data, big);
    c.align(4)?;
    let total = c.u32()? as usize;
    c.align(8)?;
    let end = c.pos.checked_add(total)?;
    if end > data.len() {
        return None;
    }
    let mut props = SniProps::default();
    while c.pos < end {
        c.align(8)?;
        if c.pos >= end {
            break;
        }
        let key = c.string_max(64)?;
        let sig = c.signature_str()?;
        let sb = sig.as_bytes();
        let tl = type_len(sb)?;
        if tl != sb.len() {
            return None;
        }
        // The variant payload is aligned to the contained type.
        c.align(align_of(sb)?)?;
        match (key.as_str(), sig.as_str()) {
            ("Id", "s") => props.id = Some(c.string_max(MAX_ID_CHARS)?),
            ("Title", "s") => props.title = Some(c.string_max(MAX_TITLE_CHARS)?),
            ("Status", "s") => props.status = Some(c.string_max(64)?),
            ("IconName", "s") => props.icon_name = Some(c.string_max(MAX_ID_CHARS)?),
            ("AttentionIconName", "s") => {
                props.attention_icon_name = Some(c.string_max(MAX_ID_CHARS)?)
            }
            ("IconPixmap", "a(iiay)") | ("IconPixmap", "a(uuay)") => {
                props.icon_pixmap = parse_pixmap_array(&mut c);
            }
            ("AttentionIconPixmap", "a(iiay)") | ("AttentionIconPixmap", "a(uuay)") => {
                props.attention_icon_pixmap = parse_pixmap_array(&mut c);
            }
            ("ToolTip", "(sa(iiay)ss)") | ("ToolTip", "(sa(uuay)ss)") => {
                c.align(8)?;
                let _icon_name = c.string_max(MAX_ID_CHARS)?;
                skip_array_with_elem_align(&mut c, 8)?;
                let title = c.string_max(MAX_TOOLTIP_CHARS)?;
                let description = c.string_max(MAX_TOOLTIP_CHARS)?;
                props.tooltip = Some(Tooltip { title, description });
            }
            ("ToolTip", "s") => {
                let title = c.string_max(MAX_TOOLTIP_CHARS)?;
                props.tooltip = Some(Tooltip {
                    title,
                    description: String::new(),
                });
            }
            ("ItemIsMenu", "b") => props.item_is_menu = c.bool()?,
            ("Menu", "o") | ("Menu", "s") => {
                let path = c.string_max(MAX_PATH_CHARS)?;
                if is_valid_menu_path(&path) {
                    props.menu_path = Some(path);
                }
            }
            _ => c.skip_one(sb)?,
        }
        if c.pos > end {
            return None;
        }
    }
    if c.pos != end {
        return None;
    }
    Some(props)
}

fn is_valid_menu_path(path: &str) -> bool {
    let p = path.trim();
    !p.is_empty() && p.starts_with('/') && p != "/" && p != "/NO_DBUSMENU"
}

pub(crate) fn parse_menu_layout(data: &[u8], big: bool) -> Option<MenuTree> {
    let mut c = Cursor::new(data, big);
    c.align(8)?;
    let revision = c.u32()?;
    c.align(8)?;
    let mut count = 1usize;
    let root = parse_menu_entry(&mut c, 0, &mut count)?;
    Some(MenuTree { revision, root })
}

fn parse_menu_entry(c: &mut Cursor<'_>, depth: u8, count: &mut usize) -> Option<MenuNode> {
    c.align(8)?;
    let id = c.i32()?;
    let mut node = MenuNode {
        id,
        ..MenuNode::default()
    };

    // a{sv} properties
    c.align(4)?;
    let plen = c.u32()? as usize;
    c.align(8)?;
    let pend = c.pos.checked_add(plen)?;
    if pend > c.data.len() {
        return None;
    }
    while c.pos < pend {
        c.align(8)?;
        if c.pos >= pend {
            break;
        }
        let key = c.string_max(64)?;
        let sig = c.signature_str()?;
        let sb = sig.as_bytes();
        if type_len(sb) != Some(sb.len()) {
            return None;
        }
        c.align(align_of(sb)?)?;
        match (key.as_str(), sig.as_str()) {
            ("label", "s") => {
                let raw = c.string_max(MAX_LABEL_CHARS)?;
                node.label = Some(clean_menu_label(&raw));
            }
            ("type", "s") => {
                let t = c.string_max(64)?;
                node.is_separator = t == "separator";
            }
            ("enabled", "b") => node.enabled = c.bool()?,
            ("visible", "b") => node.visible = c.bool()?,
            ("toggle-type", "s") => {
                let t = c.string_max(32)?;
                node.toggle_type = match t.as_str() {
                    "checkmark" => Some(ToggleType::Checkmark),
                    "radio" => Some(ToggleType::Radio),
                    _ => None,
                };
            }
            ("toggle-state", "i") => node.toggle_state = c.i32()?,
            ("toggle-state", "b") => node.toggle_state = i32::from(c.bool()?),
            ("children-display", "s") => {
                let t = c.string_max(32)?;
                node.has_submenu = t == "submenu";
            }
            _ => c.skip_one(sb)?,
        }
        if c.pos > pend {
            return None;
        }
    }
    if c.pos != pend {
        return None;
    }

    // av children
    c.align(4)?;
    let clen = c.u32()? as usize;
    let cend = c.pos.checked_add(clen)?;
    if cend > c.data.len() {
        return None;
    }
    if depth < MAX_MENU_DEPTH {
        while c.pos < cend {
            if *count >= MAX_MENU_NODES {
                c.pos = cend;
                break;
            }
            let child_sig = c.signature_str()?;
            let cb = child_sig.as_bytes();
            if type_len(cb) != Some(cb.len()) {
                return None;
            }
            c.align(align_of(cb)?)?;
            if child_sig == "(ia{sv}av)" {
                *count += 1;
                let child = parse_menu_entry(c, depth + 1, count)?;
                node.children.push(child);
            } else {
                c.skip_one(cb)?;
            }
            if c.pos > cend {
                return None;
            }
        }
        if c.pos != cend {
            return None;
        }
    } else {
        c.pos = cend;
    }
    Some(node)
}

/// Strip DBusMenu mnemonic underscores: `_File` -> `File`, `__` -> `_`.
pub(crate) fn clean_menu_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

pub(crate) fn parse_single_string(data: &[u8], big: bool) -> Option<String> {
    let mut c = Cursor::new(data, big);
    c.string_max(4096)
}

pub(crate) fn parse_variant_string(data: &[u8], big: bool) -> Option<String> {
    let mut c = Cursor::new(data, big);
    let sig = c.signature_str()?;
    if sig != "s" && sig != "o" {
        return None;
    }
    c.string_max(4096)
}

pub(crate) fn parse_string_array(data: &[u8], big: bool, max_items: usize) -> Option<Vec<String>> {
    let mut c = Cursor::new(data, big);
    c.align(4)?;
    let total = c.u32()? as usize;
    c.align(4)?;
    let end = c.pos.checked_add(total)?;
    if end > data.len() {
        return None;
    }
    let mut out = Vec::new();
    while c.pos < end && out.len() < max_items {
        out.push(c.string_max(1024)?);
    }
    Some(out)
}

pub(crate) fn parse_three_strings(data: &[u8], big: bool) -> Option<(String, String, String)> {
    let mut c = Cursor::new(data, big);
    let a = c.string_max(1024)?;
    let b = c.string_max(1024)?;
    let d = c.string_max(1024)?;
    Some((a, b, d))
}

pub(crate) fn parse_layout_updated(data: &[u8], big: bool) -> Option<(u32, i32)> {
    let mut c = Cursor::new(data, big);
    let revision = c.u32()?;
    let parent = c.i32()?;
    Some((revision, parent))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_str(buf: &mut Vec<u8>, s: &str) {
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    fn put_sig(buf: &mut Vec<u8>, s: &str) {
        buf.push(s.len() as u8);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    fn align8(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
    }

    fn align4(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    fn build_entry(node: &TestNode, buf: &mut Vec<u8>) {
        align8(buf);
        buf.extend_from_slice(&node.id.to_le_bytes());
        // dict props
        align4(buf);
        let dict_start_len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        align8(buf);
        let dict_start = buf.len();
        for (k, v) in &node.props {
            align8(buf);
            put_str(buf, k);
            match v {
                TestVal::S(s) => {
                    put_sig(buf, "s");
                    align4(buf);
                    put_str(buf, s);
                }
                TestVal::B(b) => {
                    put_sig(buf, "b");
                    align4(buf);
                    buf.extend_from_slice(&(u32::from(*b)).to_le_bytes());
                }
                TestVal::I(i) => {
                    put_sig(buf, "i");
                    align4(buf);
                    buf.extend_from_slice(&i.to_le_bytes());
                }
            }
        }
        let dict_len = (buf.len() - dict_start) as u32;
        buf[dict_start_len_pos..dict_start_len_pos + 4].copy_from_slice(&dict_len.to_le_bytes());
        // children av
        align4(buf);
        let children_len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        let children_start = buf.len();
        for child in &node.children {
            put_sig(buf, "(ia{sv}av)");
            align8(buf);
            build_entry(child, buf);
        }
        let children_len = (buf.len() - children_start) as u32;
        buf[children_len_pos..children_len_pos + 4].copy_from_slice(&children_len.to_le_bytes());
    }

    fn put_pixmap_array(buf: &mut Vec<u8>, pixmaps: &[(u32, u32, &[u8])]) {
        align4(buf);
        let len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        align8(buf);
        let start = buf.len();
        for (w, h, pixels) in pixmaps {
            align8(buf);
            buf.extend_from_slice(&w.to_le_bytes());
            buf.extend_from_slice(&h.to_le_bytes());
            buf.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
            buf.extend_from_slice(pixels);
        }
        let len = (buf.len() - start) as u32;
        buf[len_pos..len_pos + 4].copy_from_slice(&len.to_le_bytes());
    }

    fn put_prop_header(buf: &mut Vec<u8>, key: &str, sig: &str) {
        align8(buf);
        put_str(buf, key);
        put_sig(buf, sig);
    }

    fn begin_dict(buf: &mut Vec<u8>) -> (usize, usize) {
        align4(buf);
        let len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        align8(buf);
        (len_pos, buf.len())
    }

    fn finish_array(buf: &mut [u8], len_pos: usize, start: usize) {
        let len = (buf.len() - start) as u32;
        buf[len_pos..len_pos + 4].copy_from_slice(&len.to_le_bytes());
    }

    enum TestVal {
        S(&'static str),
        B(bool),
        I(i32),
    }

    struct TestNode {
        id: i32,
        props: Vec<(&'static str, TestVal)>,
        children: Vec<TestNode>,
    }

    fn layout_bytes(root: &TestNode) -> Vec<u8> {
        let mut buf = Vec::new();
        // reply body (u(ia{sv}av))
        align8(&mut buf);
        buf.extend_from_slice(&7u32.to_le_bytes());
        align8(&mut buf);
        build_entry(root, &mut buf);
        buf
    }

    #[test]
    fn menu_layout_parses_flags_submenu_and_limits() {
        let root = TestNode {
            id: 0,
            props: vec![],
            children: vec![
                TestNode {
                    id: 1,
                    props: vec![
                        ("label", TestVal::S("_Open &__Run")),
                        ("enabled", TestVal::B(false)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 2,
                    props: vec![("type", TestVal::S("separator"))],
                    children: vec![],
                },
                TestNode {
                    id: 3,
                    props: vec![
                        ("label", TestVal::S("Dark Mode")),
                        ("toggle-type", TestVal::S("checkmark")),
                        ("toggle-state", TestVal::I(1)),
                        ("children-display", TestVal::S("submenu")),
                    ],
                    children: vec![],
                },
            ],
        };
        let bytes = layout_bytes(&root);
        let tree = parse_menu_layout(&bytes, false).unwrap();
        assert_eq!(tree.revision, 7);
        assert_eq!(tree.root.children.len(), 3);
        let first = &tree.root.children[0];
        assert_eq!(first.label.as_deref(), Some("Open &_Run"));
        assert!(!first.enabled);
        assert!(tree.root.children[1].is_separator);
        let sub = &tree.root.children[2];
        assert!(sub.has_submenu);
        assert_eq!(sub.toggle_type, Some(ToggleType::Checkmark));
        assert_eq!(sub.toggle_state, 1);
    }

    #[test]
    fn menu_layout_preserves_visibility_headings_and_unchecked_toggles() {
        let root = TestNode {
            id: 0,
            props: vec![],
            children: vec![
                TestNode {
                    id: 1,
                    props: vec![
                        ("label", TestVal::S("_Wi-Fi")),
                        ("enabled", TestVal::B(false)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 2,
                    props: vec![
                        ("label", TestVal::S("Hidden network")),
                        ("visible", TestVal::B(false)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 3,
                    props: vec![
                        ("label", TestVal::S("Enable Networking")),
                        ("toggle-type", TestVal::S("checkmark")),
                        ("toggle-state", TestVal::I(1)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 4,
                    props: vec![
                        ("label", TestVal::S("Enable Wi-Fi")),
                        ("toggle-type", TestVal::S("checkmark")),
                        ("toggle-state", TestVal::I(0)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 5,
                    props: vec![
                        ("label", TestVal::S("Cafe")),
                        ("toggle-type", TestVal::S("radio")),
                        ("toggle-state", TestVal::I(0)),
                    ],
                    children: vec![],
                },
                TestNode {
                    id: 6,
                    props: vec![
                        ("label", TestVal::S("More networks")),
                        ("children-display", TestVal::S("submenu")),
                    ],
                    children: vec![],
                },
            ],
        };
        let tree = parse_menu_layout(&layout_bytes(&root), false).unwrap();
        let children = &tree.root.children;
        assert_eq!(children.len(), 6);
        assert_eq!(children[0].label.as_deref(), Some("Wi-Fi"));
        assert!(!children[0].enabled);
        assert!(children[0].visible);
        assert!(!children[1].visible);
        assert_eq!(children[2].toggle_state, 1);
        assert_eq!(children[3].toggle_type, Some(ToggleType::Checkmark));
        assert_eq!(children[3].toggle_state, 0);
        assert_eq!(children[4].toggle_type, Some(ToggleType::Radio));
        assert_eq!(children[4].toggle_state, 0);
        assert!(children[5].has_submenu);
        assert!(children[5].children.is_empty());
    }

    #[test]
    fn label_cleaning_rules() {
        assert_eq!(clean_menu_label("_Preferences..."), "Preferences...");
        assert_eq!(clean_menu_label("__Double__Under__"), "_Double_Under_");
        assert_eq!(clean_menu_label("my__file_name"), "my_filename");
        assert_eq!(clean_menu_label("  _File_  "), "File");
    }

    #[test]
    fn menu_depth_and_node_caps() {
        let mut node = TestNode {
            id: 100,
            props: vec![("label", TestVal::S("leaf"))],
            children: vec![],
        };
        for id in (1..=30).rev() {
            node = TestNode {
                id,
                props: vec![],
                children: vec![node],
            };
        }
        let root = TestNode {
            id: 0,
            props: vec![],
            children: vec![node],
        };
        let tree = parse_menu_layout(&layout_bytes(&root), false).unwrap();
        let mut depth = 0;
        let mut cur = &tree.root;
        while let Some(next) = cur.children.first() {
            depth += 1;
            cur = next;
        }
        assert!(depth <= MAX_MENU_DEPTH as usize + 1);
        assert!(depth > 1);
    }

    #[test]
    fn sni_properties_parse_pixmap_tooltip_and_menu() {
        let mut buf = Vec::new();
        let (total_pos, start) = begin_dict(&mut buf);
        put_prop_header(&mut buf, "Id", "s");
        align4(&mut buf);
        put_str(&mut buf, "org.example.Item");
        put_prop_header(&mut buf, "Title", "s");
        align4(&mut buf);
        put_str(&mut buf, "Example");
        put_prop_header(&mut buf, "Menu", "o");
        align4(&mut buf);
        put_str(&mut buf, "/MenuBar");
        put_prop_header(&mut buf, "ToolTip", "(sa(iiay)ss)");
        align8(&mut buf);
        put_str(&mut buf, "icon");
        put_pixmap_array(&mut buf, &[]);
        put_str(&mut buf, "Tip title");
        put_str(&mut buf, "Tip body");
        put_prop_header(&mut buf, "IconPixmap", "a(iiay)");
        align4(&mut buf);
        put_pixmap_array(&mut buf, &[(2, 1, &[10, 20, 30, 40, 50, 60, 70, 80])]);
        put_prop_header(&mut buf, "ItemIsMenu", "b");
        align4(&mut buf);
        buf.extend_from_slice(&1u32.to_le_bytes());
        put_prop_header(&mut buf, "Unknown", "s");
        align4(&mut buf);
        put_str(&mut buf, "ignored");
        finish_array(&mut buf, total_pos, start);

        let props = parse_sni_properties_all(&buf, false).unwrap();
        assert_eq!(props.id.as_deref(), Some("org.example.Item"));
        assert_eq!(props.title.as_deref(), Some("Example"));
        assert_eq!(props.menu_path.as_deref(), Some("/MenuBar"));
        assert!(props.item_is_menu);
        let tip = props.tooltip.unwrap();
        assert_eq!(tip.title, "Tip title");
        assert_eq!(tip.description, "Tip body");
        let pix = props.icon_pixmap.unwrap();
        assert_eq!((pix.width, pix.height), (2, 1));
        assert_eq!(&*pix.pixels, &[20, 30, 40, 10, 60, 70, 80, 50]);
    }

    #[test]
    fn pixmap_bad_dimensions_are_rejected() {
        let mut buf = Vec::new();
        let (total_pos, start) = begin_dict(&mut buf);
        put_prop_header(&mut buf, "IconPixmap", "a(iiay)");
        align4(&mut buf);
        // one bad pixmap: dims claim huge but only 4 bytes
        put_pixmap_array(&mut buf, &[(9999, 9999, &[0, 0, 0, 0])]);
        finish_array(&mut buf, total_pos, start);
        let props = parse_sni_properties_all(&buf, false).unwrap();
        assert!(props.icon_pixmap.is_none());
    }
}

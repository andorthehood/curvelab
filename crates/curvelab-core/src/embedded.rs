//! CurveLab's document-level XMP property stores the complete settings JSON.
use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata, OpenOptions},
    ops::Range,
    path::{Path, PathBuf},
};

#[cfg(not(unix))]
use std::io::Seek;

use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node};
use tempfile::{Builder, TempPath};

use crate::{dng::decoded_dimensions, saved_patch::validate_saved_patch};
use dng_tiff::{
    BigTableReader, merge_bigtable_blocks, read_packet, read_packet_from, write_packet,
};
use model::{
    color::ColorTransform,
    settings::{CurveSet, PatchMask, RetouchOperation, Settings},
};

pub const NAMESPACE: &str = "https://github.com/andorthehood/curvelab/ns/1.0/";
pub const PROPERTY: &str = "Settings";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XMP_PADDING: usize = 4096;

#[derive(Clone, Copy)]
enum Encoding {
    Utf8(bool),
    Utf16Le(bool),
    Utf16Be(bool),
    Utf32Le(bool),
    Utf32Be(bool),
}

impl Encoding {
    fn decode(packet: &[u8]) -> Result<(Self, String)> {
        let encoding = if packet.starts_with(b"\xff\xfe\0\0") {
            Self::Utf32Le(true)
        } else if packet.starts_with(b"\0\0\xfe\xff") {
            Self::Utf32Be(true)
        } else if packet.starts_with(b"\xef\xbb\xbf") {
            Self::Utf8(true)
        } else if packet.starts_with(b"\xff\xfe") {
            Self::Utf16Le(true)
        } else if packet.starts_with(b"\xfe\xff") {
            Self::Utf16Be(true)
        } else if packet.len() >= 4 && packet[0] != 0 && packet[1..4] == [0, 0, 0] {
            Self::Utf32Le(false)
        } else if packet.len() >= 4 && packet[..3] == [0, 0, 0] && packet[3] != 0 {
            Self::Utf32Be(false)
        } else if packet.len() >= 4 && packet[1] == 0 && packet[3] == 0 {
            Self::Utf16Le(false)
        } else if packet.len() >= 4 && packet[0] == 0 && packet[2] == 0 {
            Self::Utf16Be(false)
        } else {
            Self::Utf8(false)
        };
        let text = match encoding {
            Self::Utf8(bom) => std::str::from_utf8(&packet[if bom { 3 } else { 0 }..])?.to_owned(),
            Self::Utf16Le(bom) | Self::Utf16Be(bom) => {
                let payload = &packet[if bom { 2 } else { 0 }..];
                let (pairs, remaining) = payload.as_chunks::<2>();
                ensure!(remaining.is_empty(), "Truncated UTF-16 XMP packet");
                let endian = if matches!(encoding, Self::Utf16Le(_)) {
                    u16::from_le_bytes
                } else {
                    u16::from_be_bytes
                };
                let units: Vec<_> = pairs.iter().copied().map(endian).collect();
                String::from_utf16(&units).context("Invalid UTF-16 XMP packet")?
            }
            Self::Utf32Le(bom) | Self::Utf32Be(bom) => {
                let payload = &packet[if bom { 4 } else { 0 }..];
                let (words, remaining) = payload.as_chunks::<4>();
                ensure!(remaining.is_empty(), "Truncated UTF-32 XMP packet");
                let endian = if matches!(encoding, Self::Utf32Le(_)) {
                    u32::from_le_bytes
                } else {
                    u32::from_be_bytes
                };
                words
                    .iter()
                    .copied()
                    .map(|word| char::from_u32(endian(word)).context("Invalid UTF-32 XMP packet"))
                    .collect::<Result<String>>()?
            }
        };
        // Some TIFF writers include a trailing NUL in the XMP tag's byte count.
        Ok((encoding, text.trim_end_matches('\0').to_owned()))
    }

    fn unit(self) -> usize {
        match self {
            Self::Utf8(_) => 1,
            Self::Utf16Le(_) | Self::Utf16Be(_) => 2,
            _ => 4,
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8(bom) => {
                let mut bytes = if bom {
                    b"\xef\xbb\xbf".to_vec()
                } else {
                    Vec::new()
                };
                bytes.extend(text.as_bytes());
                bytes
            }
            Self::Utf16Le(bom) | Self::Utf16Be(bom) => {
                let endian = if matches!(self, Self::Utf16Le(_)) {
                    u16::to_le_bytes
                } else {
                    u16::to_be_bytes
                };
                let mut bytes = Vec::new();
                if bom {
                    bytes.extend(endian(0xfeff));
                }
                for unit in text.encode_utf16() {
                    bytes.extend(endian(unit));
                }
                bytes
            }
            Self::Utf32Le(bom) | Self::Utf32Be(bom) => {
                let endian = if matches!(self, Self::Utf32Le(_)) {
                    u32::to_le_bytes
                } else {
                    u32::to_be_bytes
                };
                let mut bytes = Vec::new();
                if bom {
                    bytes.extend(endian(0xfeff));
                }
                for value in text.chars() {
                    bytes.extend(endian(value as u32));
                }
                bytes
            }
        }
    }
}

fn parse_xml(xml: &str) -> Result<Document<'_>> {
    Document::parse(xml).context("Existing DNG XMP packet could not be parsed")
}

fn rdf_root<'a, 'input>(doc: &'a Document<'input>) -> Result<Node<'a, 'input>> {
    let mut roots = doc
        .descendants()
        .filter(|node| node.has_tag_name((RDF, "RDF")));
    let rdf = roots
        .next()
        .context("XMP packet does not contain an RDF document")?;
    ensure!(
        roots.next().is_none(),
        "XMP packet contains multiple RDF documents"
    );
    Ok(rdf)
}

struct Property {
    range: Range<usize>,
    is_attribute: bool,
    value: Option<String>,
}

fn find_property(rdf: Node<'_, '_>) -> Result<Option<Property>> {
    let mut property = None;
    for description in rdf
        .children()
        .filter(|node| node.has_tag_name((RDF, "Description")))
    {
        for attribute in description
            .attributes()
            .filter(|attr| attr.namespace() == Some(NAMESPACE) && attr.name() == PROPERTY)
        {
            ensure!(property.is_none(), "Duplicate embedded CurveLab settings");
            property = Some(Property {
                range: attribute.range_value(),
                is_attribute: true,
                value: Some(attribute.value().to_owned()),
            });
        }
        for node in description
            .children()
            .filter(|node| node.has_tag_name((NAMESPACE, PROPERTY)))
        {
            ensure!(property.is_none(), "Duplicate embedded CurveLab settings");
            let simple =
                !node.children().any(|child| child.is_element()) && node.attributes().len() == 0;
            let value = simple.then(|| {
                node.children()
                    .filter(|child| child.is_text())
                    .filter_map(|child| child.text())
                    .collect()
            });
            property = Some(Property {
                range: node.range(),
                is_attribute: false,
                value,
            });
        }
    }
    Ok(property)
}

/// Check for the property itself, including malformed settings that must not
/// be replaced without an explicit request.
pub fn has_settings(path: &Path) -> Result<bool> {
    let Some(packet) = read_packet(path)? else {
        return Ok(false);
    };
    let (_, xml) = Encoding::decode(&packet)?;
    let doc = parse_xml(&xml)?;
    Ok(find_property(rdf_root(&doc)?)?.is_some())
}

pub fn read_settings(path: &Path) -> Result<Settings> {
    let packet = read_packet(path)?.context("DNG does not contain CurveLab settings")?;
    let (_, xml) = Encoding::decode(&packet)?;
    let doc = parse_xml(&xml)?;
    settings_from_rdf(rdf_root(&doc)?)
}

fn settings_from_rdf(rdf: Node<'_, '_>) -> Result<Settings> {
    optional_settings_from_rdf(rdf)?.context("DNG does not contain CurveLab settings")
}

fn optional_settings_from_rdf(rdf: Node<'_, '_>) -> Result<Option<Settings>> {
    find_property(rdf)?
        .map(|property| {
            let value = property
                .value
                .context("CurveLab XMP Settings property must contain JSON text")?;
            Settings::from_json(&value).context("Invalid embedded CurveLab settings")
        })
        .transpose()
}

fn escape(text: &str, attribute: bool) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if attribute => escaped.push_str("&quot;"),
            '\'' if attribute => escaped.push_str("&apos;"),
            '\n' if attribute => escaped.push_str("&#10;"),
            '\r' => escaped.push_str("&#13;"),
            '\t' if attribute => escaped.push_str("&#9;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn element(json: &str) -> String {
    format!(
        "<curvelab:Settings xmlns:curvelab=\"{NAMESPACE}\">{}</curvelab:Settings>",
        escape(json, false)
    )
}

fn description(json: &str) -> String {
    format!(
        "<rdf:Description xmlns:rdf=\"{RDF}\" rdf:about=\"\">{}</rdf:Description>",
        element(json)
    )
}

fn patch_xml(xml: &str, json: &str, replace: bool) -> Result<String> {
    let doc = parse_xml(xml)?;
    patch_rdf(xml, rdf_root(&doc)?, json, replace)
}

fn patch_rdf(xml: &str, rdf: Node<'_, '_>, json: &str, replace: bool) -> Result<String> {
    let mut updated = xml.to_owned();
    if let Some(property) = find_property(rdf)? {
        ensure!(
            replace,
            "DNG already contains CurveLab settings; use --force to replace them"
        );
        let replacement = if property.is_attribute {
            escape(json, true)
        } else {
            element(json)
        };
        updated.replace_range(property.range, &replacement);
    } else {
        let range = rdf.range();
        let markup = &xml[range.clone()];
        if let Some(body) = markup.strip_suffix("/>") {
            let qname = markup[1..]
                .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
                .next()
                .context("Invalid RDF root element")?;
            updated.replace_range(range, &format!("{body}>{}</{qname}>", description(json)));
        } else {
            let close = range.start
                + markup
                    .rfind("</")
                    .context("RDF root has no closing element")?;
            updated.insert_str(close, &description(json));
        }
    }
    Ok(updated)
}

fn new_xml(json: &str) -> String {
    format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"{RDF}\">{}</rdf:RDF></x:xmpmeta>\n<?xpacket end=\"w\"?>",
        description(json)
    )
}

/// Reuse the XMP tag's existing allocated bytes where its outer XML padding
/// permits. Growing a packet reserves space for subsequent edits without
/// repeatedly copying the potentially large unrelated XMP data.
fn pad_packet(mut xml: String, encoding: Encoding, original_len: usize) -> Result<Vec<u8>> {
    let doc = parse_xml(&xml)?;
    let after_root = doc.root_element().range().end;
    let padding_end = doc
        .root()
        .children()
        .find(|node| {
            node.range().start >= after_root
                && node.pi().is_some_and(|pi| {
                    pi.target == "xpacket"
                        && pi
                            .value
                            .is_some_and(|value| value.trim_start().starts_with("end"))
                })
        })
        .map_or(xml.len(), |node| node.range().start);
    let padding_start = xml[..padding_end]
        .trim_end_matches(|c: char| c.is_ascii_whitespace())
        .len()
        .max(after_root);
    xml.replace_range(padding_start..padding_end, "");
    let minimum = encoding.encode(&xml).len();
    let unit = encoding.unit();
    let reserve = if minimum <= original_len && (original_len - minimum).is_multiple_of(unit) {
        (original_len - minimum) / unit
    } else {
        XMP_PADDING.div_ceil(unit)
    };
    xml.insert_str(padding_start, &" ".repeat(reserve));
    Ok(encoding.encode(&xml))
}

fn update_packet(packet: Option<&[u8]>, json: &str, replace: bool) -> Result<Vec<u8>> {
    if let Some(packet) = packet {
        let (encoding, xml) = Encoding::decode(packet)?;
        pad_packet(patch_xml(&xml, json, replace)?, encoding, packet.len())
    } else {
        pad_packet(new_xml(json), Encoding::Utf8(false), 0)
    }
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> Result<bool> {
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Ok(false);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if before.creation_time() != after.creation_time() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Update a private, same-directory file copy, verify the embedded settings,
/// and atomically replace the original only after a complete successful write.
pub fn write_settings(path: &Path, settings: &Settings, replace: bool) -> Result<()> {
    let json = settings.to_json()?;
    rewrite_settings_packet(path, |_, packet| {
        let updated = update_packet(packet, &json, replace)?;
        Ok(Some((updated, settings.clone())))
    })?;
    Ok(())
}

/// Copy selected JSON object keys from one DNG to another, including saved
/// patch data when retouches are selected. Arrays are copied as whole values.
pub fn copy_settings(
    source: &Path,
    destination: &Path,
    keys: &[String],
    force: bool,
) -> Result<bool> {
    ensure!(!keys.is_empty(), "Select at least one settings key");
    let source = source
        .canonicalize()
        .context("Could not resolve source DNG")?;
    let destination = destination
        .canonicalize()
        .context("Could not resolve destination DNG")?;
    let before = fs::metadata(&source)?;
    let source_settings = read_settings(&source).context("Could not read source settings")?;
    let source_json = serde_json::to_value(&source_settings)?;
    let mut selected = Vec::new();
    // Parent paths sort before their descendants, so the order of the
    // arguments does not affect the result.
    for key in keys.iter().collect::<BTreeSet<_>>() {
        let mut value = &source_json;
        for segment in key.split('.') {
            value = value
                .as_object()
                .and_then(|object| object.get(segment))
                .with_context(|| format!("Unknown source settings key '{key}'"))?;
        }
        selected.push((key, value));
    }
    let copy_retouches = keys.iter().any(|key| key == "retouches");
    let blocks = if copy_retouches {
        let mut digests = BTreeSet::new();
        for operation in &source_settings.retouches {
            if let RetouchOperation::Patch(patch) = operation {
                digests.insert(patch.patch_digest.to_ascii_lowercase());
                if let PatchMask::Embedded { digest } = &patch.mask {
                    digests.insert(digest.to_ascii_lowercase());
                }
            }
        }
        let references: Vec<_> = digests.iter().map(String::as_str).collect();
        let bytes = if references.is_empty() {
            Vec::new()
        } else {
            BigTableReader::open(&source)?.read_blocks(&references)?
        };
        digests.into_iter().zip(bytes).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    ensure!(
        same_snapshot(&before, &fs::metadata(&source)?)?,
        "Source DNG changed during copy"
    );
    if source == destination {
        return Ok(false);
    }

    rewrite_settings_packet(&destination, |snapshot, packet| {
        let existing = match packet {
            Some(packet) => {
                let (_, xml) = Encoding::decode(packet)?;
                let doc = parse_xml(&xml)?;
                optional_settings_from_rdf(rdf_root(&doc)?)?
            }
            None => None,
        };
        let mut destination_json =
            serde_json::to_value(existing.clone().unwrap_or_else(default_settings))?;
        for (key, source_value) in selected {
            let mut value = &mut destination_json;
            for segment in key.split('.') {
                value = value
                    .as_object_mut()
                    .and_then(|object| object.get_mut(segment))
                    .with_context(|| format!("Key '{key}' does not exist in destination settings; copy its parent object to replace it"))?;
            }
            *value = source_value.clone();
        }
        let settings: Settings = serde_json::from_value(destination_json)
            .context("Copied keys do not form valid CurveLab settings")?;
        settings.validate()?;
        let changed = existing.as_ref() != Some(&settings);
        ensure!(
            existing.is_none() || !changed || force,
            "Selected destination settings differ; use --force to replace them"
        );

        let mut blocks_changed = false;
        if !blocks.is_empty() {
            let snapshot = snapshot.private_copy()?;
            blocks_changed = merge_bigtable_blocks(snapshot, &blocks)?;
            let [width, height] = decoded_dimensions(snapshot)?;
            let mut reader = BigTableReader::open(snapshot)?;
            for operation in &settings.retouches {
                if let RetouchOperation::Patch(patch) = operation {
                    ensure!(
                        patch.target[2] <= width && patch.target[3] <= height,
                        "Saved patch target extends beyond the destination image"
                    );
                    validate_saved_patch(&mut reader, patch)?;
                }
            }
        }
        if !changed && !blocks_changed {
            return Ok(None);
        }
        let updated = update_packet(packet, &settings.to_json()?, existing.is_some())?;
        Ok(Some((updated, settings)))
    })
}

fn default_settings() -> Settings {
    let identity = vec![[0.0, 0.0], [1.0, 1.0]];
    Settings::new(
        0.0,
        [0.0, 0.0, 1.0, 1.0],
        ColorTransform::prophoto(),
        CurveSet::rgb(identity.clone(), identity.clone(), identity),
    )
}

#[cfg(test)]
thread_local! {
    static COPY_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct LockedDng {
    path: PathBuf,
    source: File,
    before: Metadata,
    copy: Option<TempPath>,
}

impl LockedDng {
    fn check_snapshot(&self) -> Result<()> {
        ensure!(
            same_snapshot(&self.before, &self.source.metadata()?)?
                && same_snapshot(&self.before, &fs::metadata(&self.path)?)?,
            "DNG changed during update"
        );
        Ok(())
    }

    /// Only create the private copy when a write is needed. Copying settings
    /// with binary patches may need to stage those blocks during preparation.
    fn private_copy(&mut self) -> Result<&Path> {
        if self.copy.is_none() {
            self.check_snapshot()?;
            let parent = self.path.parent().context("DNG has no parent directory")?;
            let temp = Builder::new()
                .prefix(".curvelab-")
                .suffix(".dng")
                .tempfile_in(parent)?;
            #[cfg(test)]
            COPY_ATTEMPTS.set(COPY_ATTEMPTS.get() + 1);
            #[cfg(unix)]
            let count =
                fs::copy(&self.path, temp.path()).context("Could not copy DNG for safe update")?;
            // Windows locks can prevent reading through a separate handle.
            #[cfg(not(unix))]
            let count = {
                self.source.rewind()?;
                std::io::copy(&mut self.source, &mut temp.as_file())
                    .context("Could not copy DNG for safe update")?
            };
            ensure!(count == self.before.len(), "DNG changed while being copied");
            self.copy = Some(temp.into_temp_path());
        }
        Ok(self.copy.as_deref().unwrap())
    }
}

fn rewrite_settings_packet(
    path: &Path,
    prepare: impl FnOnce(&mut LockedDng, Option<&[u8]>) -> Result<Option<(Vec<u8>, Settings)>>,
) -> Result<bool> {
    let path = path.canonicalize().context("Could not resolve DNG path")?;
    let source = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .context("Could not open DNG for update")?;
    source.try_lock().context("Could not lock DNG for update")?;
    let before = source.metadata()?;
    ensure!(before.is_file(), "Expected a regular DNG file");
    let mut snapshot = LockedDng {
        path,
        source,
        before,
        copy: None,
    };
    snapshot.check_snapshot()?;
    let packet = read_packet_from(&mut snapshot.source)?;
    let plan = prepare(&mut snapshot, packet.as_deref());
    snapshot.check_snapshot()?;
    let Some((updated, settings)) = plan? else {
        return Ok(false);
    };
    let temp_path = snapshot.private_copy()?;
    write_packet(temp_path, &updated)?;
    ensure!(
        read_settings(temp_path)? == settings,
        "Embedded settings failed verification"
    );
    let updated_file = OpenOptions::new().write(true).open(temp_path)?;
    updated_file.set_permissions(snapshot.before.permissions())?;
    updated_file.sync_all()?;
    drop(updated_file);
    snapshot.check_snapshot()?;
    snapshot
        .copy
        .take()
        .unwrap()
        .persist(&snapshot.path)
        .context("Could not atomically replace DNG")?;
    #[cfg(unix)]
    File::open(
        snapshot
            .path
            .parent()
            .context("DNG has no parent directory")?,
    )?
    .sync_all()
    .context("DNG replaced, but its directory could not be synchronized")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dng::load_dng;
    use model::{color::ColorTransform, settings::CurveSet};
    use rawler::formats::tiff::{Value, writer::TiffWriter};

    fn fixture(path: &Path, xmp: Option<&[u8]>) {
        let mut writer = TiffWriter::new(File::create(path).unwrap()).unwrap();
        let samples = [0u16, 3000, 65535, 32768, 42000, 100];
        let data = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect::<Vec<_>>();
        let offset = writer.write_data(&data).unwrap();
        let mut ifd = writer.new_directory();
        ifd.add_value(256u16, Value::Long(vec![2]));
        ifd.add_value(257u16, Value::Long(vec![1]));
        ifd.add_value(258u16, Value::Short(vec![16; 3]));
        ifd.add_value(259u16, Value::Short(vec![1]));
        ifd.add_value(262u16, Value::Short(vec![34892])); // LinearRaw
        ifd.add_value(273u16, Value::Long(vec![offset]));
        ifd.add_value(277u16, Value::Short(vec![3]));
        ifd.add_value(278u16, Value::Long(vec![1]));
        ifd.add_value(279u16, Value::Long(vec![data.len() as u32]));
        ifd.add_value(284u16, Value::Short(vec![1]));
        ifd.add_value(50706u16, Value::Byte(vec![1, 4, 0, 0])); // DNGVersion
        ifd.add_value(50707u16, Value::Byte(vec![1, 1, 0, 0])); // DNGBackwardVersion
        if let Some(packet) = xmp {
            ifd.add_value(700u16, Value::Byte(packet.to_vec()));
        }
        writer.build(ifd).unwrap();
    }

    fn settings(rotation: f64) -> Settings {
        let anchors = vec![[0.0, 1.0], [1.0, 0.0]];
        Settings::new(
            rotation,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::rgb(anchors.clone(), anchors.clone(), anchors),
        )
    }

    #[test]
    fn rejects_changes_during_no_op_preparation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.dng");
        fixture(&path, None);
        write_settings(&path, &settings(1.0), false).unwrap();
        let copies = COPY_ATTEMPTS.get();
        let error = rewrite_settings_packet(&path, |snapshot, _| {
            let source = &snapshot.source;
            source.set_len(source.metadata()?.len() + 1)?;
            Ok(None)
        })
        .unwrap_err();
        assert!(error.to_string().contains("DNG changed during update"));
        assert_eq!(copies, COPY_ATTEMPTS.get());
    }

    #[test]
    fn copying_retouches_carries_referenced_blocks_and_keeps_raw_pixels() {
        use crate::saved_patch::fixture as patch_fixture;

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("destination.dng");
        fixture(&destination, None);
        let original_pixels = load_dng(&destination).unwrap();
        let (source, mut patch) = patch_fixture();
        patch.target = [1, 0, 2, 1];
        let PatchMask::Embedded { digest } = &patch.mask else {
            panic!("expected an embedded mask");
        };
        let references = [patch.patch_digest.as_str(), digest.as_str()];
        let blocks = BigTableReader::open(source.path())
            .unwrap()
            .read_blocks(&references)
            .unwrap();
        let mut source_settings = settings(1.0);
        source_settings
            .retouches
            .push(RetouchOperation::Patch(patch.clone()));
        write_settings(source.path(), &source_settings, false).unwrap();
        let source_bytes = fs::read(source.path()).unwrap();

        // Copying color alone does not pull in any patch data.
        assert!(copy_settings(source.path(), &destination, &["color".into()], false).unwrap());
        assert!(BigTableReader::open(&destination).is_err());
        let mut expected = read_settings(&destination).unwrap();
        assert!(expected.retouches.is_empty());

        assert!(copy_settings(source.path(), &destination, &["retouches".into()], true).unwrap());
        expected.retouches = source_settings.retouches.clone();
        assert_eq!(read_settings(&destination).unwrap(), expected);
        let mut reader = BigTableReader::open(&destination).unwrap();
        assert_eq!(reader.read_blocks(&references).unwrap(), blocks);
        validate_saved_patch(&mut reader, &patch).unwrap();
        assert_eq!(load_dng(&destination).unwrap(), original_pixels);
        assert_eq!(fs::read(source.path()).unwrap(), source_bytes);

        let unchanged = fs::read(&destination).unwrap();
        assert!(!copy_settings(source.path(), &destination, &["retouches".into()], false).unwrap());
        assert_eq!(fs::read(&destination).unwrap(), unchanged);
        assert!(
            !copy_settings(source.path(), source.path(), &["retouches".into()], false).unwrap()
        );

        // A patch whose target is outside the destination must fail atomically.
        patch.target = [2, 0, 3, 1];
        source_settings.retouches = vec![RetouchOperation::Patch(patch)];
        write_settings(source.path(), &source_settings, true).unwrap();
        assert!(copy_settings(source.path(), &destination, &["retouches".into()], true).is_err());
        assert_eq!(fs::read(&destination).unwrap(), unchanged);
    }

    #[test]
    fn creates_xmp_and_preserves_dng_pixels_and_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scan.dng");
        fixture(&path, None);
        let original = load_dng(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        assert!(!has_settings(&path).unwrap());
        assert!(read_settings(&path).is_err());
        let expected = settings(1.0);
        write_settings(&path, &expected, false).unwrap();
        assert!(has_settings(&path).unwrap());
        assert_eq!(read_settings(&path).unwrap(), expected);
        assert_eq!(load_dng(&path).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }

    #[test]
    fn replaces_only_curvelab_property_when_forced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scan.dng");
        let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:CreatorTool="Original scanner"/></rdf:RDF></x:xmpmeta>"#;
        fixture(&path, Some(xmp));
        let first = settings(1.0);
        let second = settings(2.0);
        write_settings(&path, &first, false).unwrap();
        let unchanged = fs::read(&path).unwrap();
        assert!(write_settings(&path, &second, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), unchanged);
        write_settings(&path, &second, true).unwrap();
        assert_eq!(read_settings(&path).unwrap(), second);
        let after = read_packet(&path).unwrap().unwrap();
        let (_, text) = Encoding::decode(&after).unwrap();
        let old_description = r#"<rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:CreatorTool="Original scanner"/>"#;
        assert!(text.contains(old_description));
        assert_eq!(fs::metadata(&path).unwrap().len() as usize, unchanged.len());
    }

    #[test]
    fn refuses_to_overwrite_unreadable_xmp() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scan.dng");
        for packet in [b"<xmpmeta>".as_slice(), b"<junk/>".as_slice()] {
            fixture(&path, Some(packet));
            let before = fs::read(&path).unwrap();
            assert!(has_settings(&path).is_err());
            assert!(write_settings(&path, &settings(1.0), true).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn reuses_xmp_padding_and_preserves_existing_xml_and_encoding() {
        let other = r#"<rdf:Description rdf:about="" xmlns:tiff="http://ns.adobe.com/tiff/1.0/" tiff:Orientation="1" xmlns:s="urn:scanner" s:FilmSource=""/>"#;
        let xml = format!(
            "<?xpacket begin=\"\u{feff}\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"{RDF}\">{other}</rdf:RDF></x:xmpmeta>{}<?xpacket end=\"w\"?>",
            " ".repeat(4096)
        );
        let json = settings(1.0).to_json().unwrap();
        for encoding in [
            Encoding::Utf8(false),
            Encoding::Utf8(true),
            Encoding::Utf16Le(true),
            Encoding::Utf16Be(false),
            Encoding::Utf32Le(true),
            Encoding::Utf32Be(false),
        ] {
            let input = encoding.encode(&xml);
            let output = update_packet(Some(&input), &json, false).unwrap();
            assert_eq!(output.len(), input.len());
            let (_, decoded) = Encoding::decode(&output).unwrap();
            assert!(decoded.contains(other));
            let parsed = parse_xml(&decoded).unwrap();
            assert_eq!(
                find_property(rdf_root(&parsed).unwrap())
                    .unwrap()
                    .unwrap()
                    .value
                    .as_deref(),
                Some(json.as_str())
            );
        }
    }

    #[test]
    fn accepts_attribute_form_and_empty_rdf_document() {
        let json = settings(1.0).to_json().unwrap();
        let existing = format!(
            r#"<rdf:RDF xmlns:rdf="{RDF}"><rdf:Description xmlns:c="{NAMESPACE}" c:Settings="invalid JSON"/></rdf:RDF>"#
        );
        let updated = patch_xml(&existing, &json, true).unwrap();
        let doc = parse_xml(&updated).unwrap();
        assert_eq!(
            find_property(rdf_root(&doc).unwrap())
                .unwrap()
                .unwrap()
                .value
                .as_deref(),
            Some(json.as_str())
        );
        let empty = format!(r#"<r:RDF xmlns:r="{RDF}"/>"#);
        let updated = patch_xml(&empty, &json, false).unwrap();
        let doc = parse_xml(&updated).unwrap();
        assert_eq!(
            find_property(rdf_root(&doc).unwrap())
                .unwrap()
                .unwrap()
                .value
                .as_deref(),
            Some(json.as_str())
        );
    }
}

//! Tiny protobuf wire-format reader/patcher for Antigravity metadata blobs.
//!
//! Only the four wire types Antigravity uses are accepted. Unknown fields are
//! copied byte-for-byte in their original order, which is important because
//! `f15` carries an opaque binary payload that must survive a round-trip.

const WIRE_VARINT: u64 = 0;
const WIRE_64BIT: u64 = 1;
const WIRE_LEN: u64 = 2;
const WIRE_32BIT: u64 = 5;

const FIELD_METADATA: u64 = 25;
const FIELD_HEADLESS: u64 = 12;
const FIELD_PROJECT_ID: u64 = 18;
const FIELD_SUMMARY_BLOB: u64 = 17;

#[derive(Debug, Clone)]
enum FieldValue<'a> {
    Varint(u64),
    Fixed64,
    Len(&'a [u8]),
    Fixed32,
}

#[derive(Debug, Clone)]
struct Field<'a> {
    number: u64,
    value: FieldValue<'a>,
    raw: &'a [u8],
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    while *pos < bytes.len() {
        if shift >= 64 {
            return Err("varint is too long".to_string());
        }
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err("truncated varint".to_string())
}

fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn parse_fields(bytes: &[u8]) -> Result<Vec<Field<'_>>, String> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let start = pos;
        let tag = read_varint(bytes, &mut pos)?;
        let number = tag >> 3;
        let wire = tag & 0x7;
        if number == 0 {
            return Err("invalid field number 0".to_string());
        }
        let value = match wire {
            WIRE_VARINT => {
                let value = read_varint(bytes, &mut pos)?;
                FieldValue::Varint(value)
            }
            WIRE_64BIT => {
                if pos + 8 > bytes.len() {
                    return Err("truncated 64-bit field".to_string());
                }
                pos += 8;
                FieldValue::Fixed64
            }
            WIRE_LEN => {
                let len = read_varint(bytes, &mut pos)?;
                let len = usize::try_from(len)
                    .map_err(|_| "length-delimited field is too large".to_string())?;
                if pos + len > bytes.len() {
                    return Err("truncated length-delimited field".to_string());
                }
                let value = &bytes[pos..pos + len];
                pos += len;
                FieldValue::Len(value)
            }
            WIRE_32BIT => {
                if pos + 4 > bytes.len() {
                    return Err("truncated 32-bit field".to_string());
                }
                pos += 4;
                FieldValue::Fixed32
            }
            other => return Err(format!("invalid wire type {other}")),
        };
        fields.push(Field {
            number,
            value,
            raw: &bytes[start..pos],
        });
    }
    Ok(fields)
}

fn encode_varint_field(number: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint((number << 3) | WIRE_VARINT, &mut out);
    write_varint(value, &mut out);
    out
}

fn encode_len_field(number: u64, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint((number << 3) | WIRE_LEN, &mut out);
    write_varint(value.len() as u64, &mut out);
    out.extend_from_slice(value);
    out
}

fn len_bytes<'a>(field: &'a Field<'a>) -> Option<&'a [u8]> {
    match &field.value {
        FieldValue::Len(bytes) => Some(bytes),
        _ => None,
    }
}

/// Patch the metadata blob's surface marker, headless marker and project id.
///
/// * `f25` (varint) is set to `target_surface` (`1` = App GUI, `2` = CLI).
/// * `f12` is dropped when `strip_f12` is true.
/// * `f18` (UTF-8 project id) is overridden when it is absent, empty or the
///   CLI's synthetic `default-cli-project`.
pub fn patch_trajectory_metadata_blob(
    blob: &[u8],
    target_surface: u64,
    strip_f12: bool,
    project_id_override: Option<&str>,
) -> Result<Vec<u8>, String> {
    let fields = parse_fields(blob)?;
    let mut out = Vec::with_capacity(blob.len() + 16);
    let mut wrote_metadata = false;
    let mut project_seen = false;

    for field in fields {
        if field.number == FIELD_METADATA && matches!(field.value, FieldValue::Varint(_)) {
            if !wrote_metadata {
                out.extend_from_slice(&encode_varint_field(FIELD_METADATA, target_surface));
                wrote_metadata = true;
            }
            continue;
        }
        if field.number == FIELD_HEADLESS && strip_f12 {
            continue;
        }
        if field.number == FIELD_PROJECT_ID {
            if let (Some(override_pid), FieldValue::Len(bytes)) =
                (project_id_override, &field.value)
            {
                let existing = std::str::from_utf8(bytes).unwrap_or("");
                if existing.is_empty() || existing == "default-cli-project" {
                    if !project_seen {
                        out.extend_from_slice(&encode_len_field(
                            FIELD_PROJECT_ID,
                            override_pid.as_bytes(),
                        ));
                        project_seen = true;
                    }
                    continue;
                }
                project_seen = true;
                out.extend_from_slice(field.raw);
                continue;
            }
        }
        out.extend_from_slice(field.raw);
    }

    if !wrote_metadata {
        out.extend_from_slice(&encode_varint_field(FIELD_METADATA, target_surface));
    }
    if let Some(pid) = project_id_override {
        if !project_seen {
            // An existing non-empty, non-default f18 was kept above and marked
            // project_seen; only absent f18 reaches here.
            out.extend_from_slice(&encode_len_field(FIELD_PROJECT_ID, pid.as_bytes()));
        }
    }
    Ok(out)
}

/// Read the UTF-8 project id stored in field `18`.
pub fn read_project_id(blob: &[u8]) -> Option<String> {
    let fields = parse_fields(blob).ok()?;
    for field in fields {
        if field.number == FIELD_PROJECT_ID {
            if let Some(bytes) = len_bytes(&field) {
                let text = std::str::from_utf8(bytes).ok()?;
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
        }
    }
    None
}

/// Read the varint surface marker stored in field `25`.
pub fn read_surface(blob: &[u8]) -> Option<u64> {
    let fields = parse_fields(blob).ok()?;
    for field in fields {
        if field.number == FIELD_METADATA {
            if let FieldValue::Varint(value) = field.value {
                return Some(value);
            }
        }
    }
    None
}

/// Patch field `17` inside a raw conversation summary message.
///
/// The nested message is updated with the same rules as
/// [`patch_trajectory_metadata_blob`] and the outer length prefix is
/// re-encoded.
pub fn patch_raw_summary_f17(
    raw_summary: &[u8],
    target_surface: u64,
    strip_f12: bool,
    project_id_override: Option<&str>,
) -> Result<Vec<u8>, String> {
    let fields = parse_fields(raw_summary)?;
    let mut out = Vec::with_capacity(raw_summary.len() + 16);
    let mut found_f17 = false;
    for field in fields {
        if field.number == FIELD_SUMMARY_BLOB {
            if let Some(inner) = len_bytes(&field) {
                let patched = patch_trajectory_metadata_blob(
                    inner,
                    target_surface,
                    strip_f12,
                    project_id_override,
                )?;
                out.extend_from_slice(&encode_len_field(FIELD_SUMMARY_BLOB, &patched));
                found_f17 = true;
                continue;
            }
        }
        out.extend_from_slice(field.raw);
    }
    if !found_f17 {
        let patched =
            patch_trajectory_metadata_blob(&[], target_surface, strip_f12, project_id_override)?;
        out.extend_from_slice(&encode_len_field(FIELD_SUMMARY_BLOB, &patched));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint_field(number: u64, value: u64) -> Vec<u8> {
        encode_varint_field(number, value)
    }

    fn len_field(number: u64, value: &[u8]) -> Vec<u8> {
        encode_len_field(number, value)
    }

    #[test]
    fn patches_surface_and_preserves_opaque_f15() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&len_field(15, &[0, 1, 2, 255, 10, 20]));
        blob.extend_from_slice(&varint_field(25, 1));
        let patched = patch_trajectory_metadata_blob(&blob, 2, false, None).unwrap();
        assert_eq!(read_surface(&patched), Some(2));
        let fields = parse_fields(&patched).unwrap();
        assert!(fields.iter().any(|field| {
            field.number == 15
                && matches!(&field.value, FieldValue::Len(data) if *data == [0, 1, 2, 255, 10, 20])
        }));
    }

    #[test]
    fn appends_surface_when_absent_and_strips_f12() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&len_field(12, &[8, 1]));
        blob.extend_from_slice(&len_field(15, b"binary"));
        let patched = patch_trajectory_metadata_blob(&blob, 2, true, None).unwrap();
        assert_eq!(read_surface(&patched), Some(2));
        let fields = parse_fields(&patched).unwrap();
        assert!(!fields.iter().any(|field| field.number == 12));
        assert!(fields.iter().any(|field| field.number == 15));
    }

    #[test]
    fn overrides_only_missing_empty_or_default_project_id() {
        let missing = len_field(15, b"x");
        let patched = patch_trajectory_metadata_blob(&missing, 1, true, Some("proj-1")).unwrap();
        assert_eq!(read_project_id(&patched).as_deref(), Some("proj-1"));

        let mut default = Vec::new();
        default.extend_from_slice(&len_field(18, b"default-cli-project"));
        let patched = patch_trajectory_metadata_blob(&default, 1, true, Some("proj-1")).unwrap();
        assert_eq!(read_project_id(&patched).as_deref(), Some("proj-1"));

        let mut existing = Vec::new();
        existing.extend_from_slice(&len_field(18, b"proj-real"));
        let patched = patch_trajectory_metadata_blob(&existing, 1, true, Some("proj-1")).unwrap();
        assert_eq!(read_project_id(&patched).as_deref(), Some("proj-real"));
    }

    #[test]
    fn rejects_invalid_wire_types_and_truncated_input() {
        assert!(patch_trajectory_metadata_blob(&[0x0b], 1, true, None).is_err());
        assert!(patch_trajectory_metadata_blob(&[0x0a, 0x05, 0x00], 1, true, None).is_err());
        assert!(patch_trajectory_metadata_blob(&[0x80], 1, true, None).is_err());
    }

    #[test]
    fn patches_nested_summary_f17_and_reencodes_length() {
        let inner = {
            let mut bytes = varint_field(25, 1);
            bytes.extend_from_slice(&len_field(12, &[8, 1]));
            bytes
        };
        let mut outer = Vec::new();
        outer.extend_from_slice(&len_field(1, b"title"));
        outer.extend_from_slice(&len_field(17, &inner));
        let patched = patch_raw_summary_f17(&outer, 2, true, Some("proj")).unwrap();
        let fields = parse_fields(&patched).unwrap();
        let f17 = fields
            .iter()
            .find(|field| field.number == 17)
            .and_then(len_bytes)
            .expect("f17");
        assert_eq!(read_surface(f17), Some(2));
        assert_eq!(read_project_id(f17).as_deref(), Some("proj"));
        assert!(!parse_fields(f17)
            .unwrap()
            .iter()
            .any(|field| field.number == 12));
    }
}

// `meta.json` — the immutable VM identity DTO (design item 22), ported from
// the TS oracle `sandbox/src/core/spec.ts:95-126` (`VmMeta`,
// `META_SCHEMA_VERSION`) and the read path in `sandbox/src/core/registry.ts`
// (`Registry.status`, which sets `metaError` on unreadable meta or an
// unsupported `schemaVersion`).
//
// Wire contract (corpus C-STATE `meta-identity`):
//   - `schemaVersion` must be the supported version (1); a mismatch is an
//     error distinct from "unreadable" (TS renders
//     `meta.json schemaVersion <n> unsupported`);
//   - the identity fields are type-checked (corrupt fields rejected);
//   - `spec` is an opaque JSON payload here — VmSpec *resolution* lives in
//     the config/spec layer, not the registry;
//   - unknown fields are accepted (tolerant readers stay tolerant, RS-01);
//     they are simply not carried into the DTO.
//
// Note on strictness: the TS `status()` read path only JSON-parses and checks
// `schemaVersion` (it does not type-check individual fields). This port is
// deliberately stricter per the rewrite contract ("corrupt fields rejected"):
// a meta with a wrong-typed identity field fails to parse instead of being
// listed with a broken DTO. Unknown *extra* fields remain accepted.

use alloc::string::{String, ToString};

use vb_model::domain::VmId;
use vb_model::json::{json_number, parse, Value};

/// `META_SCHEMA_VERSION` (`spec.ts:96`): the only supported meta schema.
pub const META_SCHEMA_VERSION: i64 = 1;

/// Guest architectures the registry knows about (TS `GuestArch`,
/// `guest-profile.ts`; kept local because the base-hash `Arch` enum lives in
/// the separate vb-hash crate and the registry must not depend on it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuestArch {
    X86_64,
    Aarch64,
}

impl GuestArch {
    pub fn parse(s: &str) -> Option<GuestArch> {
        match s {
            "x86_64" => Some(GuestArch::X86_64),
            "aarch64" => Some(GuestArch::Aarch64),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            GuestArch::X86_64 => "x86_64",
            GuestArch::Aarch64 => "aarch64",
        }
    }
}

/// Parsed, validated `meta.json` (TS `VmMeta` interface, `spec.ts:107-126`).
#[derive(Clone, Debug, PartialEq)]
pub struct VmMeta {
    pub schema_version: f64,
    pub id: String,
    pub name: String,
    pub created: String,
    /// Content hash of the read-only base image the overlay was created from.
    pub base_hash: String,
    pub guest: GuestArch,
    /// Opaque resolved-spec payload (validated by the config/spec layer, not
    /// here; missing renders as `Value::Null`).
    pub spec: Value,
    /// Host workspace dir (canonical; never deleted by any verb).
    pub workspace_dir: String,
    /// Boot generation: seeds the cloud-init instance-id; bumped by `rebuild`.
    pub generation: String,
    /// Workspace disk size in MiB (rebuild recreates at the same size).
    pub workspace_mb: f64,
}

/// Failure modes of [`parse_meta`]. The `detail` strings are shaped for the
/// TS `Registry.status` `metaError` rendering (`registry.ts:605-611`).
#[derive(Clone, Debug, PartialEq)]
pub enum MetaError {
    /// File content is not valid JSON / not a JSON object.
    Unreadable { detail: String },
    /// `schemaVersion` is not the supported version (TS: `unsupported`).
    UnsupportedSchemaVersion { got: f64 },
    /// A required identity field is missing or has a wrong type.
    BadField { field: &'static str },
}

impl core::fmt::Display for MetaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MetaError::Unreadable { detail } => {
                write!(f, "meta.json unreadable: {detail}")
            }
            MetaError::UnsupportedSchemaVersion { got } => {
                write!(
                    f,
                    "meta.json schemaVersion {} unsupported",
                    json_number(*got)
                )
            }
            MetaError::BadField { field } => {
                write!(f, "meta.json unreadable: field '{field}' missing or wrong type")
            }
        }
    }
}

/// Parse `meta.json` contents into a [`VmMeta`] (fail-closed on any contract
/// violation; unknown extra fields are ignored).
pub fn parse_meta(text: &str) -> Result<VmMeta, MetaError> {
    let value = parse(text).map_err(|_| MetaError::Unreadable {
        detail: "invalid json".to_string(),
    })?;
    match &value {
        Value::Obj(_) => {}
        _ => {
            return Err(MetaError::Unreadable {
                detail: "not a JSON object".to_string(),
            })
        }
    }

    let schema_version = number_field(&value, "schemaVersion", "schemaVersion")?;
    // Version gate first: a future schema's fields are not even tried.
    if schema_version != META_SCHEMA_VERSION as f64 {
        return Err(MetaError::UnsupportedSchemaVersion { got: schema_version });
    }
    let id = string_field(&value, "id", "id")?;
    // The id doubles as a path component/socket name: enforce the VM_ID_RE
    // charset here too (TS enforces it at every entry point via assertVmId).
    VmId::new(&id).map_err(|_| MetaError::BadField { field: "id" })?;
    let name = string_field(&value, "name", "name")?;
    let created = string_field(&value, "created", "created")?;
    let base_hash = string_field(&value, "baseHash", "baseHash")?;
    let guest = GuestArch::parse(&string_field(&value, "guest", "guest")?)
        .ok_or(MetaError::BadField { field: "guest" })?;
    let workspace_dir = string_field(&value, "workspaceDir", "workspaceDir")?;
    let generation = string_field(&value, "generation", "generation")?;
    let workspace_mb = number_field(&value, "workspaceMb", "workspaceMb")?;
    // `spec` is an opaque payload; a missing one is tolerated as Null (the TS
    // reader never inspects it).
    let spec = value.get("spec").cloned().unwrap_or(Value::Null);

    Ok(VmMeta {
        schema_version,
        id,
        name,
        created,
        base_hash,
        guest,
        spec,
        workspace_dir,
        generation,
        workspace_mb,
    })
}

fn string_field(value: &Value, key: &str, label: &'static str) -> Result<String, MetaError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or(MetaError::BadField { field: label })
}

fn number_field(value: &Value, key: &str, label: &'static str) -> Result<f64, MetaError> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or(MetaError::BadField { field: label })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{
      "schemaVersion": 1,
      "id": "vm-1",
      "name": "vm-1",
      "created": "2026-12-16T00:00:00Z",
      "baseHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "guest": "x86_64",
      "spec": { "schemaVersion": 1, "guest": "x86_64", "memMb": 4096 },
      "workspaceDir": "/home/user/ws",
      "generation": "gen-abc123",
      "workspaceMb": 10240
    }"#;

    #[test]
    fn parses_valid_meta() {
        let meta = parse_meta(VALID).expect("valid meta must parse");
        assert_eq!(meta.schema_version, 1.0);
        assert_eq!(meta.id, "vm-1");
        assert_eq!(meta.guest, GuestArch::X86_64);
        assert_eq!(meta.generation, "gen-abc123");
        assert_eq!(meta.workspace_mb, 10240.0);
        assert_eq!(meta.workspace_dir, "/home/user/ws");
        assert_eq!(meta.base_hash.len(), 64);
    }

    #[test]
    fn unknown_fields_are_accepted() {
        let text = r#"{
          "schemaVersion": 1, "id": "vm-1", "name": "n", "created": "c",
          "baseHash": "b", "guest": "aarch64", "spec": null,
          "workspaceDir": "/w", "generation": "g", "workspaceMb": 512,
          "futureField": { "nested": [1, 2, 3] }, "alsoFuture": true
        }"#;
        let meta = parse_meta(text).expect("extra fields must be tolerated");
        assert_eq!(meta.guest, GuestArch::Aarch64);
    }

    #[test]
    fn aarch64_guest_parses() {
        let text = VALID.replace("\"guest\": \"x86_64\"", "\"guest\": \"aarch64\"");
        assert_eq!(parse_meta(&text).unwrap().guest, GuestArch::Aarch64);
    }

    #[test]
    fn corrupt_guest_rejected() {
        let text = VALID.replace("\"guest\": \"x86_64\"", "\"guest\": \"sparc\"");
        assert!(matches!(
            parse_meta(&text),
            Err(MetaError::BadField { field: "guest" })
        ));
    }

    #[test]
    fn corrupt_field_types_rejected() {
        // workspaceMb as string
        let text = VALID.replace("\"workspaceMb\": 10240", "\"workspaceMb\": \"10240\"");
        assert!(matches!(parse_meta(&text), Err(MetaError::BadField { .. })));
        // id as number
        let text = VALID.replace("\"id\": \"vm-1\"", "\"id\": 7");
        assert!(matches!(parse_meta(&text), Err(MetaError::BadField { .. })));
        // missing required field
        let text = VALID.replace("\"generation\": \"gen-abc123\",", "");
        assert!(matches!(parse_meta(&text), Err(MetaError::BadField { .. })));
    }

    #[test]
    fn invalid_id_charset_rejected() {
        let text = VALID.replace("\"id\": \"vm-1\"", "\"id\": \"BAD ID\"");
        assert!(matches!(parse_meta(&text), Err(MetaError::BadField { field: "id" })));
    }

    #[test]
    fn unsupported_schema_version_is_distinct() {
        let text = VALID.replace("\"schemaVersion\": 1", "\"schemaVersion\": 2");
        assert_eq!(
            parse_meta(&text),
            Err(MetaError::UnsupportedSchemaVersion { got: 2.0 })
        );
        // The Display rendering matches the TS metaError shape.
        assert_eq!(
            MetaError::UnsupportedSchemaVersion { got: 2.0 }.to_string(),
            "meta.json schemaVersion 2 unsupported"
        );
    }

    #[test]
    fn non_object_and_garbage_are_unreadable() {
        assert!(matches!(parse_meta(""), Err(MetaError::Unreadable { .. })));
        assert!(matches!(parse_meta("not json"), Err(MetaError::Unreadable { .. })));
        assert!(matches!(parse_meta("[]"), Err(MetaError::Unreadable { .. })));
        assert!(matches!(parse_meta("null"), Err(MetaError::Unreadable { .. })));
        assert_eq!(
            MetaError::Unreadable {
                detail: "invalid json".into()
            }
            .to_string(),
            "meta.json unreadable: invalid json"
        );
    }

    #[test]
    fn spec_payload_is_opaque() {
        // spec of any JSON shape (including missing) parses.
        let text = VALID.replace(
            "\"spec\": { \"schemaVersion\": 1, \"guest\": \"x86_64\", \"memMb\": 4096 },",
            "\"spec\": 42,",
        );
        assert_eq!(parse_meta(&text).unwrap().spec, Value::Number(42.0));
        let text = VALID.replace(
            "\"spec\": { \"schemaVersion\": 1, \"guest\": \"x86_64\", \"memMb\": 4096 },",
            "",
        );
        assert_eq!(parse_meta(&text).unwrap().spec, Value::Null);
    }
}
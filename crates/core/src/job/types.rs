//! Job-type registry. Apps send a type name and typed parameters, never code or commands.
//! Schemas live here; admin-tunable limits live in the `job_types` table.

use std::sync::OnceLock;

use jsonschema::Validator;
use serde_json::{Value, json};

/// Starting limits, copied into the database once. Admin can change them afterwards.
#[derive(Debug, Clone, Copy)]
pub struct Defaults {
    pub timeout_secs: i32,
    pub mem_mb: i32,
    pub cpu_millis: i32,
    pub slots: i32,
    pub max_attempts: i32,
    /// How long output files are kept.
    pub output_days: i32,
}

/// A plain file name: safe to store, echo back and create on disk.
pub fn is_file_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 100
        && !n.starts_with('.')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub struct JobTypeDef {
    pub name: &'static str,
    pub description: &'static str,
    pub params_schema: Value,
    pub result_schema: Value,
    /// Names of parameters that hold input blob ids. They must belong to the calling app.
    pub blob_params: &'static [&'static str],
    pub defaults: Defaults,
    /// Published handler, pinned by digest. Used until an admin sets another one.
    pub image: Option<&'static str>,
    params: Validator,
    result: Validator,
}

fn problems(v: &Validator, instance: &Value) -> Vec<String> {
    // Paths only: never echo the submitted value back.
    v.iter_errors(instance)
        .take(5)
        .map(|e| {
            let p = e.instance_path().to_string();
            format!("{}: invalid", if p.is_empty() { "/" } else { &p })
        })
        .collect()
}

impl JobTypeDef {
    fn new(
        name: &'static str,
        description: &'static str,
        params_schema: Value,
        result_schema: Value,
        blob_params: &'static [&'static str],
        defaults: Defaults,
    ) -> Self {
        let compile = |s: &Value| jsonschema::validator_for(s).expect("built-in schema is valid");
        Self {
            params: compile(&params_schema),
            result: compile(&result_schema),
            name,
            description,
            params_schema,
            result_schema,
            blob_params,
            defaults,
            image: None,
        }
    }

    pub fn validate_params(&self, v: &Value) -> Result<(), Vec<String>> {
        let p = problems(&self.params, v);
        if p.is_empty() { Ok(()) } else { Err(p) }
    }

    pub fn validate_result(&self, v: &Value) -> Result<(), Vec<String>> {
        let p = problems(&self.result, v);
        if p.is_empty() { Ok(()) } else { Err(p) }
    }

    /// Blob ids named by the parameters, in schema order.
    pub fn blob_ids(&self, params: &Value) -> Vec<uuid::Uuid> {
        self.blob_params
            .iter()
            .filter_map(|k| params.get(*k)?.as_str()?.parse().ok())
            .collect()
    }
}

pub struct Registry(Vec<JobTypeDef>);

impl Registry {
    pub fn get(&self, name: &str) -> Option<&JobTypeDef> {
        self.0.iter().find(|d| d.name == name)
    }
    pub fn all(&self) -> &[JobTypeDef] {
        &self.0
    }
}

pub fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Registry(vec![echo(), ocr()]))
}

fn echo() -> JobTypeDef {
    JobTypeDef::new(
        "echo",
        "Test handler: returns its parameters. Optional sleep (s) and exit code.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "hello": {"type": "string", "maxLength": 256},
                "sleep": {"type": "integer", "minimum": 0, "maximum": 600},
                "exit":  {"type": "integer", "minimum": 0, "maximum": 255},
                "blob_id": {"type": "string", "format": "uuid"}
            }
        }),
        json!({"type": "object"}),
        &["blob_id"],
        Defaults {
            timeout_secs: 60,
            mem_mb: 64,
            cpu_millis: 500,
            slots: 1,
            max_attempts: 3,
            output_days: 30,
        },
    )
}

// From the `ocr-image` workflow run. Bump it after changing `handlers/ocr`.
const OCR_IMAGE: &str = "ghcr.io/michael-spisak/hiver-ocr@sha256:d6240ac8ce33407eaa291788c3522351b8b378b13e24bc1e407e5f7ba5d3c8c9";

fn ocr() -> JobTypeDef {
    let def = JobTypeDef::new(
        "ocr",
        "OCR of a PDF, PNG, JPEG or TIFF. Outputs searchable.pdf and text.json.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["blob_id"],
            "properties": {
                "blob_id": {"type": "string", "format": "uuid"},
                "languages": {
                    "type": "array",
                    "minItems": 1,
                    "uniqueItems": true,
                    "items": {"enum": ["deu", "eng"]}
                }
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["pages", "chars"],
            "properties": {
                "pages": {"type": "integer", "minimum": 1},
                "chars": {"type": "integer", "minimum": 0}
            }
        }),
        &["blob_id"],
        Defaults {
            timeout_secs: 1800,
            mem_mb: 2048,
            cpu_millis: 2000,
            slots: 1,
            max_attempts: 2,
            output_days: 7,
        },
    );
    JobTypeDef {
        image: Some(OCR_IMAGE),
        ..def
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_accepts_good_and_rejects_bad_params() {
        let d = registry().get("echo").unwrap();
        assert!(d.validate_params(&json!({})).is_ok());
        assert!(
            d.validate_params(&json!({"hello": "x", "sleep": 3, "exit": 0}))
                .is_ok()
        );
        for bad in [
            json!({"sleep": -1}),
            json!({"sleep": 601}),
            json!({"cmd": "rm -rf /"}),
            json!({"hello": 5}),
            json!("string"),
            json!([]),
            json!({"hello": "x".repeat(257)}),
        ] {
            assert!(d.validate_params(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_do_not_echo_values() {
        let d = registry().get("echo").unwrap();
        let e = d.validate_params(&json!({"hello": 12345})).unwrap_err();
        assert!(!e.join(" ").contains("12345"));
    }

    #[test]
    fn result_must_be_an_object() {
        let d = registry().get("echo").unwrap();
        assert!(d.validate_result(&json!({"a": 1})).is_ok());
        assert!(d.validate_result(&json!("x")).is_err());
    }

    #[test]
    fn blob_ids_are_extracted() {
        let d = registry().get("echo").unwrap();
        let id = uuid::Uuid::new_v4();
        assert_eq!(d.blob_ids(&json!({"blob_id": id.to_string()})), vec![id]);
        assert!(d.blob_ids(&json!({})).is_empty());
    }

    #[test]
    fn ocr_params_and_file_names() {
        let d = registry().get("ocr").unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        assert!(d.validate_params(&json!({"blob_id": id})).is_ok());
        assert!(
            d.validate_params(&json!({"blob_id": id, "languages": ["eng"]}))
                .is_ok()
        );
        for bad in [
            json!({}),
            json!({"blob_id": id, "languages": []}),
            json!({"blob_id": id, "languages": ["deu+--help"]}),
        ] {
            assert!(d.validate_params(&bad).is_err(), "{bad}");
        }
        assert!(is_file_name("searchable.pdf"));
        for bad in ["", ".hidden", "../x", "a/b", "a b", "x\n", &"a".repeat(101)] {
            assert!(!is_file_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn unknown_type_is_none() {
        assert!(registry().get("shell").is_none());
    }
}

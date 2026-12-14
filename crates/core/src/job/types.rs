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
}

pub struct JobTypeDef {
    pub name: &'static str,
    pub description: &'static str,
    pub params_schema: Value,
    pub result_schema: Value,
    /// Names of parameters that hold input blob ids. They must belong to the calling app.
    pub blob_params: &'static [&'static str],
    pub defaults: Defaults,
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
    R.get_or_init(|| {
        Registry(vec![JobTypeDef::new(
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
            },
        )])
    })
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
    fn unknown_type_is_none() {
        assert!(registry().get("shell").is_none());
    }
}

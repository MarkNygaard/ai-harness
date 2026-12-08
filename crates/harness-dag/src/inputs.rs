//! **Inputs a workflow declares**: the values a run is started with.
//!
//! Before these, a workflow took parameters only as free text in the task
//! (`max=2` somewhere in `$ARGUMENTS`), which each step parsed itself. Nothing
//! said a workflow took a parameter, so a person starting it by hand had to
//! know the syntax, and a run titled "2 now" quietly started 5.
//!
//! ```yaml
//! inputs:
//!   max:
//!     description: How many issues to start
//!     type: integer
//!     default: 2
//!   mode:
//!     type: string
//!     options: [nightly, catch-up]
//! ```
//!
//! A run gets each value as an environment variable named by
//! [`env_name`] (`max` → `INPUT_MAX`), for every step: a script reads it like
//! any other, and an agent can run `echo $INPUT_MAX`. Values are checked
//! against their type before the run starts, so a wrong one is refused rather
//! than discovered halfway through.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

/// What kind of value an input takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputType {
    #[default]
    String,
    Integer,
    Number,
    Boolean,
}

impl InputType {
    fn noun(self) -> &'static str {
        match self {
            InputType::String => "text",
            InputType::Integer => "a whole number",
            InputType::Number => "a number",
            InputType::Boolean => "true or false",
        }
    }
}

/// One declared input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowInput {
    /// What it is for, shown beside its field when a person starts the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: InputType,
    /// Used when the run doesn't set it. Written as YAML would (`2`, `true`,
    /// `nightly`) and kept as text.
    #[serde(
        default,
        deserialize_with = "scalar_as_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub default: Option<String>,
    /// The run can't start without it. Meaningless with a default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// For text: the only values allowed, offered as a choice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Read a YAML scalar of any kind as text.
fn scalar_as_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v = Option::<serde_yaml::Value>::deserialize(d)?;
    Ok(match v {
        None | Some(serde_yaml::Value::Null) => None,
        Some(serde_yaml::Value::String(s)) => Some(s),
        Some(serde_yaml::Value::Bool(b)) => Some(b.to_string()),
        Some(serde_yaml::Value::Number(n)) => Some(n.to_string()),
        Some(_) => {
            return Err(serde::de::Error::custom(
                "an input's default is one value: text, a number or true/false",
            ))
        }
    })
}

/// The environment variable a run gets an input as: `INPUT_` and the name in
/// capitals, with `-` as `_` (`dry-run` → `INPUT_DRY_RUN`).
pub fn env_name(input: &str) -> String {
    format!("INPUT_{}", input.to_ascii_uppercase().replace('-', "_"))
}

/// Whether `name` can name an input: a lowercase letter, then lowercase
/// letters, digits, `-` and `_`, at most 40 long.
pub fn is_valid_input_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && name.len() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Why a workflow's `inputs:` can't be used as written, if it can't.
pub(crate) fn check_declared(inputs: &BTreeMap<String, WorkflowInput>) -> Result<(), String> {
    let mut envs: BTreeMap<String, &str> = BTreeMap::new();
    for (name, input) in inputs {
        if !is_valid_input_name(name) {
            return Err(format!(
                "input `{name}`: use a short name of lowercase letters, digits, `-` and `_`, \
                 starting with a letter"
            ));
        }
        if let Some(other) = envs.insert(env_name(name), name) {
            return Err(format!(
                "inputs `{other}` and `{name}` would both be `{}`; rename one",
                env_name(name)
            ));
        }
        if !input.options.is_empty() && input.kind != InputType::String {
            return Err(format!("input `{name}`: `options` are for text inputs"));
        }
        if input.required && input.default.is_some() {
            return Err(format!(
                "input `{name}`: a required input has no default; drop one of the two"
            ));
        }
        if let Some(default) = &input.default {
            check_value(name, input, &serde_json::Value::String(default.clone()))
                .map_err(|e| format!("input `{name}`'s default: {e}"))?;
        }
    }
    Ok(())
}

/// `value` as text in the input's own form, or why it doesn't fit.
fn check_value(
    name: &str,
    input: &WorkflowInput,
    value: &serde_json::Value,
) -> Result<String, String> {
    use serde_json::Value;
    let text = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return Err(format!("`{name}` takes {}, not {value}", input.kind.noun())),
    };
    let wrong = || format!("`{name}` takes {}, not `{text}`", input.kind.noun());
    let normal = match input.kind {
        InputType::String => text,
        InputType::Integer => text.parse::<i64>().map_err(|_| wrong())?.to_string(),
        InputType::Number => {
            let n = text.parse::<f64>().map_err(|_| wrong())?;
            if !n.is_finite() {
                return Err(wrong());
            }
            text
        }
        InputType::Boolean => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => "true".to_string(),
            "false" | "no" | "0" => "false".to_string(),
            _ => return Err(wrong()),
        },
    };
    if !input.options.is_empty() && !input.options.contains(&normal) {
        return Err(format!(
            "`{name}` is one of {}, not `{normal}`",
            input
                .options
                .iter()
                .map(|o| format!("`{o}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(normal)
}

/// The values a run is started with: what it was given, checked against the
/// declaration, with defaults filled in. Ordered by name. An input with no
/// value and no default is left out (its variable is unset).
///
/// Refuses a value of the wrong type, one not among the `options`, a missing
/// required input, and a name the workflow doesn't declare, which is most
/// often a typo that would otherwise be ignored.
pub fn resolve_inputs(
    declared: &BTreeMap<String, WorkflowInput>,
    given: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(unknown) = given.keys().find(|k| !declared.contains_key(*k)) {
        return Err(if declared.is_empty() {
            format!("this workflow takes no inputs, but was given `{unknown}`")
        } else {
            format!(
                "this workflow has no input `{unknown}`; it takes {}",
                declared
                    .keys()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
    }
    let mut out = BTreeMap::new();
    for (name, input) in declared {
        let given = given
            .get(name)
            .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
        let value = match (given, &input.default) {
            (Some(v), _) => check_value(name, input, v)?,
            (None, Some(d)) => check_value(name, input, &serde_json::Value::String(d.clone()))?,
            (None, None) if input.required => {
                return Err(format!("input `{name}` is required and wasn't given"))
            }
            (None, None) => continue,
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn declared() -> BTreeMap<String, WorkflowInput> {
        serde_yaml::from_str(
            r#"
max: { type: integer, default: 2, description: How many }
dry-run: { type: boolean, default: false }
mode: { options: [nightly, catch-up] }
release: { required: true }
"#,
        )
        .unwrap()
    }

    fn given(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn defaults_fill_what_the_run_leaves_out() {
        let out = resolve_inputs(&declared(), &given(json!({ "release": "1.4" }))).unwrap();
        assert_eq!(out["max"], "2");
        assert_eq!(out["dry-run"], "false");
        assert_eq!(out["release"], "1.4");
        assert!(!out.contains_key("mode"), "no value, no default: unset");
    }

    #[test]
    fn values_are_checked_and_written_one_way() {
        let out = resolve_inputs(
            &declared(),
            &given(json!({ "max": "5", "dry-run": "yes", "mode": "nightly", "release": 2 })),
        )
        .unwrap();
        assert_eq!(
            (out["max"].as_str(), out["dry-run"].as_str()),
            ("5", "true")
        );
        assert_eq!(out["release"], "2");

        let bad = |v| resolve_inputs(&declared(), &given(v)).unwrap_err();
        assert!(bad(json!({ "max": "two", "release": "x" })).contains("whole number"));
        assert!(bad(json!({ "max": 2.5, "release": "x" })).contains("whole number"));
        assert!(bad(json!({ "dry-run": "maybe", "release": "x" })).contains("true or false"));
        assert!(bad(json!({ "mode": "weekly", "release": "x" })).contains("`nightly`, `catch-up`"));
        assert!(bad(json!({})).contains("`release` is required"));
        assert!(
            bad(json!({ "release": "  " })).contains("required"),
            "blank is not given"
        );
        let typo = bad(json!({ "mx": 3, "release": "x" }));
        assert!(
            typo.contains("no input `mx`") && typo.contains("`max`"),
            "{typo}"
        );
    }

    #[test]
    fn a_workflow_without_inputs_takes_none() {
        assert!(resolve_inputs(&BTreeMap::new(), &given(json!({})))
            .unwrap()
            .is_empty());
        assert!(
            resolve_inputs(&BTreeMap::new(), &given(json!({ "max": 1 })))
                .unwrap_err()
                .contains("takes no inputs")
        );
    }

    #[test]
    fn env_names_are_capitals_with_underscores() {
        assert_eq!(env_name("max"), "INPUT_MAX");
        assert_eq!(env_name("dry-run"), "INPUT_DRY_RUN");
    }

    #[test]
    fn a_declaration_is_checked_when_the_workflow_is_parsed() {
        let check = |yaml: &str| {
            check_declared(&serde_yaml::from_str::<BTreeMap<String, WorkflowInput>>(yaml).unwrap())
        };
        assert!(check("max: { type: integer, default: 2 }").is_ok());
        assert!(check("max: { type: integer, default: two }")
            .unwrap_err()
            .contains("default"));
        assert!(check("Max: {}").unwrap_err().contains("lowercase"));
        assert!(check("a-b: {}\na_b: {}").unwrap_err().contains("INPUT_A_B"));
        assert!(check("n: { type: integer, options: [a] }")
            .unwrap_err()
            .contains("options"));
        assert!(check("n: { required: true, default: x }")
            .unwrap_err()
            .contains("required"));
        assert!(check("n: { default: b, options: [a] }").is_err());
        // A typo in a field is caught, not ignored.
        assert!(
            serde_yaml::from_str::<BTreeMap<String, WorkflowInput>>("n: { defualt: 1 }").is_err()
        );
    }
}

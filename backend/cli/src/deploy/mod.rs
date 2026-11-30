//! Inputs every deploy command shares: `--set` overrides, the plain values they carry, and the
//! catalog parameters they set.
//!
//! An override, or an answer given step by step, holds a value as written: a boolean, a number or
//! text. It gets its catalog parameter's type here, so an unknown parameter or a mistyped value
//! fails naming the parameter before anything is sent. Ranges, choices and completeness stay with
//! the server, which validates every deployment; what a parameter accepts is described here only
//! for display.

use std::fmt;

use dotcore_proto::dotcore::catalog::v1::{
    ParameterDefinition, ParameterValue, parameter_definition, parameter_value,
};

/// A value as an override or an answer writes it, before it gets its parameter's type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlainValue {
    /// A boolean.
    Boolean(bool),

    /// A non-negative integer.
    Number(u64),

    /// Text, as every `--set` value is written.
    Text(String),
}

impl PlainValue {
    /// The value with the given type: a boolean from `true` or `false`, an integer from its
    /// decimal digits, and text from any scalar. Fails with what the type expects.
    pub(crate) fn typed(&self, kind: ValueKind) -> Result<TypedValue, ValueError> {
        match (kind, self) {
            (ValueKind::Boolean, Self::Boolean(value)) => Ok(TypedValue::Boolean(*value)),
            (ValueKind::Boolean, Self::Text(text)) => match text.as_str() {
                "true" => Ok(TypedValue::Boolean(true)),
                "false" => Ok(TypedValue::Boolean(false)),
                _ => Err(ValueError::Expected(kind)),
            },
            (ValueKind::UnsignedInteger, Self::Number(value)) => {
                Ok(TypedValue::UnsignedInteger(*value))
            }
            (ValueKind::UnsignedInteger, Self::Text(text)) => text
                .parse()
                .map(TypedValue::UnsignedInteger)
                .map_err(|_| ValueError::Expected(kind)),
            (ValueKind::Text, Self::Text(text)) => Ok(TypedValue::Text(text.clone())),
            (ValueKind::Text, Self::Number(value)) => Ok(TypedValue::Text(value.to_string())),
            (ValueKind::Text, Self::Boolean(value)) => Ok(TypedValue::Text(value.to_string())),
            (ValueKind::Boolean | ValueKind::UnsignedInteger, _) => Err(ValueError::Expected(kind)),
        }
    }
}

/// The type a parameter gives its value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ValueKind {
    /// `true` or `false`.
    Boolean,

    /// A non-negative whole number.
    UnsignedInteger,

    /// Text: a choice, free text or a secret.
    Text,
}

impl fmt::Display for ValueKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Boolean => "true or false",
            Self::UnsignedInteger => "a whole number",
            Self::Text => "text",
        })
    }
}

/// A value with its parameter's type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TypedValue {
    /// A boolean value.
    Boolean(bool),

    /// An unsigned integer value.
    UnsignedInteger(u64),

    /// A text value.
    Text(String),
}

impl From<TypedValue> for PlainValue {
    fn from(value: TypedValue) -> Self {
        match value {
            TypedValue::Boolean(value) => Self::Boolean(value),
            TypedValue::UnsignedInteger(value) => Self::Number(value),
            TypedValue::Text(value) => Self::Text(value),
        }
    }
}

/// Why a value doesn't have its parameter's type.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ValueError {
    /// The value is of another type than the parameter's.
    #[error("expects {0}")]
    Expected(ValueKind),
}

/// One `--set <id>=<value>` override, applied over the starting values.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Setting {
    /// What the override sets, such as a parameter ID.
    pub(crate) key: String,

    /// The value as written.
    pub(crate) value: PlainValue,
}

impl Setting {
    /// Parses `<key>=<value>` for clap; the value may itself contain `=`.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        match text.split_once('=') {
            Some((key, value)) if !key.is_empty() => Ok(Self {
                key: key.to_owned(),
                value: PlainValue::Text(value.to_owned()),
            }),
            _ => Err("expected <id>=<value>".to_owned()),
        }
    }
}

/// The catalog parameter value an override sets: `value` typed as the parameter `id` of
/// `definitions`.
pub(crate) fn parameter_value(
    definitions: &[ParameterDefinition],
    id: &str,
    value: &PlainValue,
) -> Result<ParameterValue, SettingError> {
    let definition = definitions
        .iter()
        .find(|definition| definition.parameter_id == id)
        .ok_or_else(|| SettingError::UnknownParameter {
            id: id.to_owned(),
            known: known(
                definitions
                    .iter()
                    .map(|definition| &definition.parameter_id),
            ),
        })?;
    let typed = typed(id, value, parameter_kind(definition))?;
    Ok(ParameterValue {
        parameter_id: id.to_owned(),
        value: Some(match typed {
            TypedValue::Boolean(value) => parameter_value::Value::Boolean(value),
            TypedValue::UnsignedInteger(value) => parameter_value::Value::UnsignedInteger(value),
            TypedValue::Text(value) => parameter_value::Value::String(value),
        }),
    })
}

/// `value` with the type `kind`, failing with the parameter `id` it was given for.
pub(crate) fn typed(
    id: &str,
    value: &PlainValue,
    kind: ValueKind,
) -> Result<TypedValue, SettingError> {
    value
        .typed(kind)
        .map_err(|expected| SettingError::Mistyped {
            id: id.to_owned(),
            expected,
        })
}

/// The value type of a catalog parameter; a definition without a type takes text, for the server
/// to reject.
pub(crate) fn parameter_kind(definition: &ParameterDefinition) -> ValueKind {
    match definition.parameter_type {
        Some(parameter_definition::ParameterType::Boolean(_)) => ValueKind::Boolean,
        Some(parameter_definition::ParameterType::UnsignedInteger(_)) => ValueKind::UnsignedInteger,
        Some(
            parameter_definition::ParameterType::StringEnum(_)
            | parameter_definition::ParameterType::Text(_)
            | parameter_definition::ParameterType::Secret(_),
        )
        | None => ValueKind::Text,
    }
}

/// What a catalog parameter accepts, as an operator reads it: its range and unit, its choices, or
/// its kind.
pub(crate) fn parameter_accepts(definition: &ParameterDefinition) -> String {
    use parameter_definition::ParameterType;

    match &definition.parameter_type {
        Some(ParameterType::Boolean(_)) => "true or false".to_owned(),
        Some(ParameterType::UnsignedInteger(range)) => {
            let bounds = match range.maximum {
                Some(maximum) => format!("{}-{maximum}", range.minimum),
                None => format!("{} or more", range.minimum),
            };
            with_unit(bounds, &range.unit)
        }
        Some(ParameterType::StringEnum(schema)) => one_of(&schema.values),
        Some(ParameterType::Text(_)) => "text".to_owned(),
        Some(ParameterType::Secret(_)) => "secret, generated when left out".to_owned(),
        None => "any value".to_owned(),
    }
}

/// Bounds followed by their unit, when there is one.
pub(crate) fn with_unit(bounds: String, unit: &str) -> String {
    if unit.is_empty() {
        bounds
    } else {
        format!("{bounds} {unit}")
    }
}

/// A list of accepted values.
pub(crate) fn one_of(values: &[String]) -> String {
    format!("one of {}", values.join(" | "))
}

/// IDs joined for an error listing what is known.
pub(crate) fn known<'a>(ids: impl Iterator<Item = &'a String>) -> String {
    ids.map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// Why an override can't set a catalog parameter.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SettingError {
    /// No parameter has this ID.
    #[error("unknown parameter {id:?}; the parameters are: {known}")]
    UnknownParameter { id: String, known: String },

    /// A value doesn't have its parameter's type; the message says what the type expects.
    #[error("parameter {id:?} {expected}")]
    Mistyped { id: String, expected: ValueError },
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        BooleanParameterSchema, SecretParameterSchema, StringEnumParameterSchema,
        TextParameterSchema, UnsignedIntegerParameterSchema,
    };

    use super::*;

    #[test]
    fn plain_values_take_their_parameter_type() {
        let cases = [
            (
                PlainValue::Boolean(true),
                ValueKind::Boolean,
                TypedValue::Boolean(true),
            ),
            (
                PlainValue::Text("false".into()),
                ValueKind::Boolean,
                TypedValue::Boolean(false),
            ),
            (
                PlainValue::Number(4),
                ValueKind::UnsignedInteger,
                TypedValue::UnsignedInteger(4),
            ),
            (
                PlainValue::Text("32768".into()),
                ValueKind::UnsignedInteger,
                TypedValue::UnsignedInteger(32768),
            ),
            (
                PlainValue::Text("f16".into()),
                ValueKind::Text,
                TypedValue::Text("f16".into()),
            ),
            (
                PlainValue::Number(8),
                ValueKind::Text,
                TypedValue::Text("8".into()),
            ),
            (
                PlainValue::Boolean(true),
                ValueKind::Text,
                TypedValue::Text("true".into()),
            ),
        ];
        for (plain, kind, typed) in cases {
            assert_eq!(
                plain.typed(kind).expect("typed"),
                typed,
                "{plain:?} as {kind:?}"
            );
        }
    }

    #[test]
    fn a_value_of_another_type_says_what_the_parameter_expects() {
        let cases = [
            (
                PlainValue::Text("yes".into()),
                ValueKind::Boolean,
                "expects true or false",
            ),
            (
                PlainValue::Number(1),
                ValueKind::Boolean,
                "expects true or false",
            ),
            (
                PlainValue::Text("-1".into()),
                ValueKind::UnsignedInteger,
                "expects a whole number",
            ),
            (
                PlainValue::Boolean(true),
                ValueKind::UnsignedInteger,
                "expects a whole number",
            ),
        ];
        for (plain, kind, message) in cases {
            let error = plain.typed(kind).expect_err("mistyped");
            assert_eq!(error.to_string(), message, "{plain:?} as {kind:?}");
        }
    }

    #[test]
    fn a_setting_splits_at_the_first_equals_sign() {
        assert_eq!(
            Setting::parse("custom=a=b").expect("setting"),
            Setting {
                key: "custom".into(),
                value: PlainValue::Text("a=b".into()),
            }
        );
        assert_eq!(
            Setting::parse("=1").expect_err("no key"),
            "expected <id>=<value>"
        );
        assert_eq!(
            Setting::parse("total").expect_err("no value"),
            "expected <id>=<value>"
        );
    }

    #[test]
    fn overrides_take_their_catalog_parameter_type() {
        let definitions = app_parameters();
        let cases = [
            ("web-search", "true", parameter_value::Value::Boolean(true)),
            ("workers", "4", parameter_value::Value::UnsignedInteger(4)),
            (
                "theme",
                "dark",
                parameter_value::Value::String("dark".into()),
            ),
            (
                "title",
                "My chat",
                parameter_value::Value::String("My chat".into()),
            ),
            (
                "admin-password",
                "s3cret",
                parameter_value::Value::String("s3cret".into()),
            ),
        ];
        for (id, text, expected) in cases {
            assert_eq!(
                parameter_value(&definitions, id, &PlainValue::Text(text.into())).expect(id),
                ParameterValue {
                    parameter_id: id.into(),
                    value: Some(expected),
                },
            );
        }
    }

    #[test]
    fn an_unknown_or_mistyped_override_names_the_parameter() {
        let definitions = app_parameters();

        let unknown = parameter_value(&definitions, "port", &PlainValue::Text("1".into()))
            .expect_err("unknown");
        let mistyped = parameter_value(&definitions, "workers", &PlainValue::Text("many".into()))
            .expect_err("mistyped");

        assert_eq!(
            unknown.to_string(),
            "unknown parameter \"port\"; the parameters are: web-search, workers, theme, title, \
             admin-password"
        );
        assert_eq!(
            mistyped.to_string(),
            "parameter \"workers\" expects a whole number"
        );
    }

    #[test]
    fn accepts_describes_each_parameter_kind() {
        let accepts = app_parameters()
            .iter()
            .map(parameter_accepts)
            .collect::<Vec<_>>();

        assert_eq!(
            accepts,
            [
                "true or false",
                "1-16 workers",
                "one of light | dark",
                "text",
                "secret, generated when left out",
            ]
        );
    }

    fn app_parameters() -> Vec<ParameterDefinition> {
        use parameter_definition::ParameterType;

        [
            (
                "web-search",
                ParameterType::Boolean(BooleanParameterSchema::default()),
            ),
            (
                "workers",
                ParameterType::UnsignedInteger(UnsignedIntegerParameterSchema {
                    minimum: 1,
                    maximum: Some(16),
                    unit: "workers".into(),
                    ..UnsignedIntegerParameterSchema::default()
                }),
            ),
            (
                "theme",
                ParameterType::StringEnum(StringEnumParameterSchema {
                    values: vec!["light".into(), "dark".into()],
                    ..StringEnumParameterSchema::default()
                }),
            ),
            ("title", ParameterType::Text(TextParameterSchema::default())),
            (
                "admin-password",
                ParameterType::Secret(SecretParameterSchema::default()),
            ),
        ]
        .into_iter()
        .map(|(id, parameter_type)| ParameterDefinition {
            parameter_id: id.into(),
            parameter_type: Some(parameter_type),
            ..ParameterDefinition::default()
        })
        .collect()
    }
}

//! Conversions between [`InstanceField`] and the `doozers.plugin.v1.InstanceField` wire type,
//! following the mapping table in `Docs/technical/protocols.md`.
//!
//! Wire to domain validates that the default is JSON. A type this version doesn't know (an
//! unspecified one, or a number added after it) becomes [`FieldType::Unknown`], so the field is
//! kept and only its value goes unchecked. It doesn't apply [`check_fields`](doozers_types::check_fields), which also looks at the other
//! fields; the core calls it on the whole list.

use doozers_proto::plugin::v1::{InstanceField as PbField, InstanceFieldType};
use doozers_types::{Error, FieldType, InstanceField, Result};

/// `InstanceField` to the wire type.
pub fn instance_field_to_proto(field: &InstanceField) -> PbField {
    let (ty, choices) = match &field.ty {
        FieldType::String => (InstanceFieldType::String, Vec::new()),
        FieldType::Integer => (InstanceFieldType::Integer, Vec::new()),
        FieldType::Boolean => (InstanceFieldType::Boolean, Vec::new()),
        FieldType::Enum { choices } => (InstanceFieldType::Enum, choices.clone()),
        FieldType::StringList => (InstanceFieldType::StringList, Vec::new()),
        FieldType::ByteSize => (InstanceFieldType::ByteSize, Vec::new()),
        FieldType::Duration => (InstanceFieldType::Duration, Vec::new()),
        FieldType::StringMap => (InstanceFieldType::StringMap, Vec::new()),
        FieldType::Unknown => (InstanceFieldType::Unspecified, Vec::new()),
    };
    PbField {
        key: field.key.clone(),
        label: field.label.clone(),
        help: field.help.clone(),
        r#type: ty.into(),
        required: field.required,
        default_json: field
            .default
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
        secret: field.secret,
        choices,
        multiline: field.multiline,
        choice_labels: field.choice_labels.clone(),
    }
}

/// The wire type to an `InstanceField`.
///
/// # Errors
///
/// [`Error::InvalidRequest`] naming the key: an unspecified or unknown type, or a default that
/// isn't JSON.
pub fn instance_field_from_proto(field: PbField) -> Result<InstanceField> {
    let key = field.key;
    let ty = match InstanceFieldType::try_from(field.r#type) {
        Ok(InstanceFieldType::String) => FieldType::String,
        Ok(InstanceFieldType::Integer) => FieldType::Integer,
        Ok(InstanceFieldType::Boolean) => FieldType::Boolean,
        Ok(InstanceFieldType::Enum) => FieldType::Enum {
            choices: field.choices,
        },
        Ok(InstanceFieldType::StringList) => FieldType::StringList,
        Ok(InstanceFieldType::ByteSize) => FieldType::ByteSize,
        Ok(InstanceFieldType::Duration) => FieldType::Duration,
        Ok(InstanceFieldType::StringMap) => FieldType::StringMap,
        // A type from a newer plugin: the field is kept, and its value isn't type-checked.
        Ok(InstanceFieldType::Unspecified) | Err(_) => FieldType::Unknown,
    };
    let default = if field.default_json.is_empty() {
        None
    } else {
        Some(serde_json::from_str(&field.default_json).map_err(|_| {
            Error::InvalidRequest(format!("the default of field {key:?} isn't JSON"))
        })?)
    };
    let mut converted = InstanceField::new(key, ty)
        .label(field.label)
        .help(field.help);
    converted.required = field.required;
    converted.default = default;
    converted.secret = field.secret;
    converted.multiline = field.multiline;
    converted.choice_labels = field.choice_labels;
    Ok(converted)
}

/// A list of fields from the wire.
///
/// # Errors
///
/// The first field that [`instance_field_from_proto`] refuses.
pub fn instance_fields_from_proto(fields: Vec<PbField>) -> Result<Vec<InstanceField>> {
    fields.into_iter().map(instance_field_from_proto).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn every_type_round_trips() {
        let fields = vec![
            InstanceField::string("a")
                .label("A")
                .help("Help.")
                .default_value("x"),
            InstanceField::integer("b").label("B").default_value(5),
            InstanceField::boolean("c").label("C").required(),
            InstanceField::choice("d", ["p", "q"]).label("D"),
            InstanceField::string_list("e")
                .label("E")
                .default_value(json!(["m"])),
            InstanceField::string("f").label("F").secret(),
            InstanceField::byte_size("g")
                .label("G")
                .default_value("50 MiB"),
            InstanceField::duration("h").label("H").default_value("30s"),
            InstanceField::string_map("i").label("I").secret(),
            InstanceField::string("j").label("J").multiline(),
        ];
        let wire: Vec<PbField> = fields.iter().map(instance_field_to_proto).collect();
        assert_eq!(wire[1].default_json, "5");
        assert_eq!(wire[3].choices, ["p", "q"]);
        assert_eq!(instance_fields_from_proto(wire).unwrap(), fields);
    }

    #[test]
    fn a_type_the_core_doesnt_know_is_kept_as_unknown() {
        let mut wire = instance_field_to_proto(&InstanceField::string("a").label("A").required());
        for unknown in [InstanceFieldType::Unspecified as i32, 99] {
            wire.r#type = unknown;
            let field = instance_field_from_proto(wire.clone()).unwrap();
            assert_eq!(field.ty, FieldType::Unknown);
            assert!(field.required);
        }
        // Back on the wire it is unspecified.
        let back = instance_field_to_proto(&instance_field_from_proto(wire).unwrap());
        assert_eq!(back.r#type(), InstanceFieldType::Unspecified);
    }

    #[test]
    fn a_default_that_isnt_json_is_refused() {
        let mut wire = instance_field_to_proto(&InstanceField::string("a").label("A"));
        wire.default_json = "{not json".into();
        let err = instance_field_from_proto(wire).unwrap_err();
        assert!(err.to_string().contains("isn't JSON"), "{err}");
    }
}

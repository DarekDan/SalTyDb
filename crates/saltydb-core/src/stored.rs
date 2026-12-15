//! How the types kept in images, logs and consensus entries read their
//! fields. What the server stores it writes whole, every field of every
//! type, and reads whole: the formats are versioned, a file of another
//! version is refused before any of it is read, so a field that is not
//! there was never written by this version.

use serde::{Deserialize, Deserializer};

/// Reads an `Option` field of a stored type: `null` is `None`, and a field
/// left out is refused. (By itself serde reads an `Option` field left out
/// as `None`; one read with a function must be there.)
pub fn required<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// What the tests of stored fields share.
#[cfg(test)]
pub(crate) mod testing {
    use ciborium::Value;
    use serde::de::DeserializeOwned;
    use serde::Serialize;

    /// The fields of what `written` is stored as: those of its map, or of
    /// the map of its variant where it is one of an enum.
    fn fields(v: &mut Value) -> &mut Vec<(Value, Value)> {
        let Value::Map(entries) = v else { panic!("stored as a map") };
        if entries.len() == 1 && entries[0].0.as_text().is_some_and(|k| k.starts_with(char::is_uppercase)) {
            let Value::Map(inner) = &mut entries[0].1 else { panic!("a variant with fields") };
            return inner;
        }
        entries
    }

    fn read<T: DeserializeOwned>(v: &Value) -> bool {
        let mut bytes = Vec::new();
        ciborium::into_writer(v, &mut bytes).unwrap();
        ciborium::from_reader::<T, _>(&bytes[..]).is_ok()
    }

    /// The fields `written` (every `Option` of it `None`) stores as null,
    /// and those of them it is still read without, as a `T`: written whole
    /// it is read.
    pub(crate) fn nulls_and_not_refused<T: DeserializeOwned>(written: &impl Serialize) -> (Vec<String>, Vec<String>) {
        let mut whole = Value::serialized(written).unwrap();
        assert!(read::<T>(&whole), "read as it was written");
        let nulls: Vec<String> = fields(&mut whole)
            .iter()
            .filter(|(_, v)| v.is_null())
            .map(|(k, _)| k.as_text().unwrap().to_string())
            .collect();
        let read_without = |field: &String| {
            let mut v = whole.clone();
            fields(&mut v).retain(|(k, _)| k.as_text() != Some(field.as_str()));
            read::<T>(&v)
        };
        let not_refused = nulls.iter().filter(|f| read_without(f)).cloned().collect();
        (nulls, not_refused)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::nulls_and_not_refused;
    use crate::dimension::{DimensionPiece, ElementEntry, ElementType, Subset};
    use crate::ops::{AddressedElement, LockTarget, Op};
    use crate::view::{AxisMove, AxisPlace, SubsetRef, ViewAxis, ViewPatch, ViewTitle};
    use serde::de::DeserializeOwned;
    use serde::Serialize;

    /// Checks one stored value, every `Option` of it `None`: that those are
    /// the fields `options` names (each written, as null), and that it is
    /// refused without any one of them. The ones it is read without are
    /// added to `read`.
    fn check<T: Serialize + DeserializeOwned>(what: &str, value: &T, options: &[&str], read: &mut Vec<String>) {
        let (nulls, not_refused) = nulls_and_not_refused::<T>(value);
        assert_eq!(nulls, options, "the fields {what} writes as null");
        read.extend(not_refused.into_iter().map(|f| format!("{what}.{f}")));
    }

    /// An `Option` field of what images, logs and consensus entries hold is
    /// written when it is `None` too (as null), and a file without it is
    /// refused, not read as if it said `None`.
    #[test]
    fn a_stored_option_left_out_is_refused() {
        let mut read = Vec::new();
        let s = || "x".to_string();

        // What images hold (and operations carry).
        let annotation = crate::annotation::Annotation {
            id: s(),
            cube: s(),
            coords: Vec::new(),
            text: s(),
            creator: s(),
            created_ms: 1,
            updated_by: None,
            updated_ms: None,
            extra: Vec::new(),
        };
        check("Annotation", &annotation, &["updated_by", "updated_ms"], &mut read);
        let user = crate::security::UserInfo {
            name: s(),
            friendly_name: s(),
            enabled: true,
            password_hash: None,
            tokens: Vec::new(),
            password_set_ms: None,
            earlier_passwords: Vec::new(),
            last_active_ms: 1,
        };
        check("UserInfo", &user, &["password_hash", "password_set_ms"], &mut read);
        let token = crate::security::ApiToken { id: s(), name: s(), hash: s(), created_ms: 1, expires_ms: None };
        check("ApiToken", &token, &["expires_ms"], &mut read);
        let element = ElementEntry { name: "x".into(), etype: ElementType::Numeric, hierarchy: None, alive: true };
        check("ElementEntry", &element, &["hierarchy"], &mut read);
        let subset = Subset { name: s(), expression: None, elements: vec![s()] };
        check("Subset", &subset, &["expression"], &mut read);
        let hierarchy =
            DimensionPiece::Hierarchy { name: s(), subsets: Vec::new(), level_names: Vec::new(), default_member: None };
        check("DimensionPiece::Hierarchy", &hierarchy, &["default_member"], &mut read);
        let cube = crate::checkpoint::CubeSnapshot {
            name: s(),
            dimensions: vec![s()],
            numeric_coords: Vec::new(),
            numeric_values: Vec::new(),
            text_coords: Vec::new(),
            text_values: Vec::new(),
            created_ms: 1,
            data_updated_ms: 2,
            shard: 0,
            rules: None,
            views: Vec::new(),
            moved: None,
        };
        check("CubeSnapshot", &cube, &["rules", "moved"], &mut read);
        let axis = ViewAxis { dimension: s(), hierarchy: s(), subset: SubsetRef::Named(s()) };
        check("ViewTitle", &ViewTitle { axis, selected: None }, &["selected"], &mut read);

        // What log records and consensus entries hold.
        let record = crate::wal::LogRecord {
            lsn: 1,
            timestamp_us: 1,
            ops: Vec::new(),
            catalog_lsn: 0,
            user: None,
            users: Vec::new(),
            depends: None,
        };
        check("LogRecord", &record, &["user", "depends"], &mut read);
        let addressed = AddressedElement { id: 1, name: s(), element_type: ElementType::Numeric, hierarchy: None };
        check("AddressedElement", &addressed, &["hierarchy"], &mut read);
        let axis_move = AxisMove { dimension: s(), to: AxisPlace::Columns(0), subset: None };
        check("AxisMove", &axis_move, &["subset"], &mut read);
        let view_patch = [
            "columns",
            "rows",
            "titles",
            "suppress_empty_columns",
            "suppress_empty_rows",
            "format_string",
            "skip_zeroes",
            "skip_calcs",
            "skip_rule_values",
            "skip_consolidated_strings",
            "axis_move",
            "mdx",
        ];
        check("ViewPatch", &ViewPatch::default(), &view_patch, &mut read);
        let chore_patch = ["start_ms", "dst_sensitive", "active", "multiple_commit", "frequency_secs"];
        check("ChorePatch", &crate::ti::ChorePatch::default(), &chore_patch, &mut read);
        let process_patch =
            ["has_security_access", "prolog", "metadata", "data", "epilog", "data_source", "parameters", "variables"];
        check("ProcessPatch", &crate::ti::ProcessPatch::default(), &process_patch, &mut read);
        let ops: [(Op, &[&str]); 12] = [
            (
                Op::ReplaceHierarchy { dimension: s(), hierarchy: s(), elements: None, edges: None },
                &["elements", "edges"],
            ),
            (
                Op::CreateSubset { dimension: s(), hierarchy: s(), name: s(), expression: None, elements: vec![s()] },
                &["expression"],
            ),
            (
                Op::AddSubsetElements { dimension: s(), hierarchy: s(), name: s(), elements: vec![s()], at: None },
                &["at"],
            ),
            (
                Op::RemoveSubsetElements { dimension: s(), hierarchy: s(), name: s(), elements: None, at: None },
                &["elements", "at"],
            ),
            (
                Op::SetAttribute { dimension: s(), hierarchy: s(), element: s(), attribute: s(), value: None },
                &["value"],
            ),
            (Op::SetRules { cube: s(), rules: None }, &["rules"]),
            (
                Op::CreateUser { name: s(), friendly_name: None, password_hash: None, enabled: true },
                &["friendly_name", "password_hash"],
            ),
            (
                Op::UpdateUser { name: s(), friendly_name: None, password_hash: None, enabled: None, earlier_kept: 0 },
                &["friendly_name", "password_hash", "enabled"],
            ),
            (Op::DiscardSandbox { owner: s(), name: s(), at_revision: None }, &["at_revision"]),
            (
                Op::CreatePrivateSubset {
                    user: s(),
                    dimension: s(),
                    hierarchy: s(),
                    name: s(),
                    expression: None,
                    elements: vec![s()],
                },
                &["expression"],
            ),
            (
                Op::RemovePrivateSubsetElements {
                    user: s(),
                    dimension: s(),
                    hierarchy: s(),
                    name: s(),
                    elements: None,
                },
                &["elements"],
            ),
            (Op::SetLock { target: LockTarget::Cube(s()), owner: None }, &["owner"]),
        ];
        for (op, options) in &ops {
            let name = format!("{op:?}");
            check(&format!("Op::{}", name.split(' ').next().unwrap()), op, options, &mut read);
        }
        assert!(read.is_empty(), "read without a field they are written with: {read:?}");
    }
}

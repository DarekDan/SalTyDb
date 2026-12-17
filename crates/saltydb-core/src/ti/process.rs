//! Stored process definitions: four procedures, a data source, parameters
//! and data source variables.

use serde::{Deserialize, Serialize};

/// Value type of a parameter or data source variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VarKind {
    Numeric,
    String,
}

impl VarKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VarKind::Numeric => "Numeric",
            VarKind::String => "String",
        }
    }

    pub fn parse(s: &str) -> Option<VarKind> {
        if s.eq_ignore_ascii_case("numeric") {
            Some(VarKind::Numeric)
        } else if s.eq_ignore_ascii_case("string") {
            Some(VarKind::String)
        } else {
            None
        }
    }
}

/// A parameter value (default or passed at execution).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ParamValue {
    Number(f64),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Parameter {
    pub name: String,
    pub prompt: String,
    pub value: ParamValue,
    pub kind: VarKind,
}

/// A data source variable: one field of each record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub kind: VarKind,
    /// 1-based field position (delimited files) or 0.
    pub position: i32,
    pub start_byte: i32,
    pub end_byte: i32,
}

/// A data source property value (the data source is an open type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SourceValue {
    Text(String),
    Number(f64),
    Bool(bool),
}

impl SourceValue {
    pub fn text(&self) -> String {
        match self {
            SourceValue::Text(t) => t.clone(),
            SourceValue::Number(n) => crate::dimension::format_number(*n),
            SourceValue::Bool(b) => b.to_string(),
        }
    }
}

/// Where the data procedures read their records from.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DataSource {
    /// `None`, `ASCII`, `ODBC`, a cube view or a dimension subset (the kinds
    /// a process reads are in `saltydb_ti::compat`), ...
    pub kind: String,
    /// The remaining properties, in the order they were given.
    pub properties: Vec<(String, SourceValue)>,
}

impl DataSource {
    pub fn none() -> DataSource {
        DataSource { kind: "None".into(), properties: Vec::new() }
    }

    pub fn get(&self, key: &str) -> Option<&SourceValue> {
        self.properties.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
    }

    pub fn text(&self, key: &str) -> Option<String> {
        self.get(key).map(SourceValue::text)
    }

    pub fn number(&self, key: &str) -> Option<f64> {
        match self.get(key)? {
            SourceValue::Number(n) => Some(*n),
            SourceValue::Text(t) => t.trim().parse().ok(),
            SourceValue::Bool(b) => Some(f64::from(u8::from(*b))),
        }
    }

    pub fn is_none(&self) -> bool {
        self.kind.is_empty() || self.kind.eq_ignore_ascii_case("none")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub name: String,
    pub has_security_access: bool,
    pub prolog: String,
    pub metadata: String,
    pub data: String,
    pub epilog: String,
    pub data_source: DataSource,
    pub parameters: Vec<Parameter>,
    pub variables: Vec<Variable>,
}

/// The parts of a process a change gives (`None`: kept as they are when
/// the change lands, so parts changed meanwhile by others stay).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessPatch {
    #[serde(deserialize_with = "crate::stored::required")]
    pub has_security_access: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub prolog: Option<String>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub metadata: Option<String>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub data: Option<String>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub epilog: Option<String>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub data_source: Option<DataSource>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub parameters: Option<Vec<Parameter>>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub variables: Option<Vec<Variable>>,
}

impl ProcessPatch {
    /// The given parts put into `p`.
    pub fn apply(&self, p: &mut Process) {
        fn put<T: Clone>(to: &mut T, from: &Option<T>) {
            if let Some(v) = from {
                *to = v.clone();
            }
        }
        put(&mut p.has_security_access, &self.has_security_access);
        put(&mut p.prolog, &self.prolog);
        put(&mut p.metadata, &self.metadata);
        put(&mut p.data, &self.data);
        put(&mut p.epilog, &self.epilog);
        put(&mut p.data_source, &self.data_source);
        put(&mut p.parameters, &self.parameters);
        put(&mut p.variables, &self.variables);
    }
}

impl Process {
    pub fn new(name: &str) -> Process {
        Process {
            name: name.to_string(),
            has_security_access: false,
            prolog: String::new(),
            metadata: String::new(),
            data: String::new(),
            epilog: String::new(),
            data_source: DataSource::none(),
            parameters: Vec::new(),
            variables: Vec::new(),
        }
    }
}

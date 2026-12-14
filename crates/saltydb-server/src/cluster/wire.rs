//! The forms messages take on the wire: errors, and cellsets of MDX run on another node.

use super::*;

/// Engine error on the wire (same variant on both ends, so REST mapping is
/// identical wherever the request came in).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    variant: String,
    a: String,
    b: String,
    x: u64,
    y: u64,
}

pub(super) fn static_kind(kind: &str) -> &'static str {
    const KINDS: &[&str] = &[
        "Dimension",
        "Hierarchy",
        "Element",
        "Edge",
        "ElementAttribute",
        "Cube",
        "Subset",
        "View",
        "Database",
        "Cellset",
        "Process",
        "Member",
        "Sandbox",
        "User",
        "Group",
        "Annotation",
        "Chore",
    ];
    KINDS.iter().find(|k| **k == kind).copied().unwrap_or("Object")
}

impl From<&Error> for WireError {
    fn from(e: &Error) -> Self {
        let w = |variant: &str, a: &str, b: &str| WireError {
            variant: variant.into(),
            a: a.into(),
            b: b.into(),
            x: 0,
            y: 0,
        };
        match e {
            Error::NotFound { kind, name } => w("NotFound", kind, name),
            Error::AlreadyExists { kind, name } => w("AlreadyExists", kind, name),
            Error::InvalidName { kind, name } => w("InvalidName", kind, name),
            Error::Invalid(m) => w("Invalid", m, ""),
            Error::TypeMismatch(m) => w("TypeMismatch", m, ""),
            Error::LeafTypeConflict(m) => w("LeafTypeConflict", m, ""),
            Error::LeafConsolidation(m) => w("LeafConsolidation", m, ""),
            Error::LeavesConsolidation => w("LeavesConsolidation", "", ""),
            Error::Cycle { parent, child } => w("Cycle", parent, child),
            Error::DuplicateEdge { parent, child } => w("DuplicateEdge", parent, child),
            Error::ConsolidatedWrite(m) => w("ConsolidatedWrite", m, ""),
            Error::RuleApplies(m) => w("RuleApplies", m, ""),
            Error::TextComponent(m) => w("TextComponent", m, ""),
            Error::StringCellUpdate(m) => w("StringCellUpdate", m, ""),
            Error::NotUpdatable(m) => w("NotUpdatable", m, ""),
            Error::ConsolidationHold(m) => w("ConsolidationHold", m, ""),
            Error::SpreadConsolidationRule => w("SpreadConsolidationRule", "", ""),
            Error::AccessDenied { code, message } => w("AccessDenied", code, message),
            Error::SignInAgain(m) => w("SignInAgain", m, ""),
            Error::WrongArity { expected, got } => WireError {
                variant: "WrongArity".into(),
                a: String::new(),
                b: String::new(),
                x: *expected as u64,
                y: *got as u64,
            },
            Error::InUse(m) => w("InUse", m, ""),
            Error::MemoryLimit(m) => w("MemoryLimit", m, ""),
            Error::Cancelled => w("Cancelled", "", ""),
            Error::LockTimeout(m) => w("LockTimeout", m, ""),
            Error::Deadlock(m) => w("Deadlock", m, ""),
            Error::Config(m) => w("Config", m, ""),
            Error::Log(m) => w("Log", m, ""),
            Error::Stored(m) => w("Stored", m, ""),
            Error::Remote(m) => w("Remote", m, ""),
            Error::Cluster { sent, message } => {
                WireError { variant: "Cluster".into(), a: message.clone(), b: String::new(), x: u64::from(*sent), y: 0 }
            }
            Error::Io(io) => w("Io", &io.to_string(), ""),
        }
    }
}

impl From<WireError> for Error {
    fn from(w: WireError) -> Self {
        match w.variant.as_str() {
            "NotFound" => Error::NotFound { kind: static_kind(&w.a), name: w.b },
            "AlreadyExists" => Error::AlreadyExists { kind: static_kind(&w.a), name: w.b },
            "InvalidName" => Error::InvalidName { kind: static_kind(&w.a), name: w.b },
            "Invalid" => Error::Invalid(w.a),
            "TypeMismatch" => Error::TypeMismatch(w.a),
            "LeafTypeConflict" => Error::LeafTypeConflict(w.a),
            "LeafConsolidation" => Error::LeafConsolidation(w.a),
            "LeavesConsolidation" => Error::LeavesConsolidation,
            "Cycle" => Error::Cycle { parent: w.a, child: w.b },
            "DuplicateEdge" => Error::DuplicateEdge { parent: w.a, child: w.b },
            "ConsolidatedWrite" => Error::ConsolidatedWrite(w.a),
            "RuleApplies" => Error::RuleApplies(w.a),
            "TextComponent" => Error::TextComponent(w.a),
            "StringCellUpdate" => Error::StringCellUpdate(w.a),
            "NotUpdatable" => Error::NotUpdatable(w.a),
            "ConsolidationHold" => Error::ConsolidationHold(w.a),
            "SpreadConsolidationRule" => Error::SpreadConsolidationRule,
            "AccessDenied" => Error::AccessDenied {
                code: match w.a.as_str() {
                    "63" => "63",
                    "64" => "64",
                    "65" => "65",
                    "67" => "67",
                    "144" => "144",
                    "146" => "146",
                    "149" => "149",
                    "179" => "179",
                    "238" => "238",
                    "239" => "239",
                    _ => "278",
                },
                message: w.b,
            },
            "SignInAgain" => Error::SignInAgain(w.a),
            "WrongArity" => Error::WrongArity { expected: w.x as usize, got: w.y as usize },
            "InUse" => Error::InUse(w.a),
            "MemoryLimit" => Error::MemoryLimit(w.a),
            "Cancelled" => Error::Cancelled,
            "LockTimeout" => Error::LockTimeout(w.a),
            "Deadlock" => Error::Deadlock(w.a),
            "Config" => Error::Config(w.a),
            "Io" => Error::Remote(format!("I/O error: {}", w.a)),
            "Stored" => Error::Stored(w.a),
            "Remote" => Error::Remote(w.a),
            "Cluster" => Error::Cluster { sent: w.x != 0, message: w.a },
            _ => Error::Log(w.a),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct WireMember {
    pub(super) dimension: String,
    pub(super) hierarchy: String,
    pub(super) element: Option<ElementId>,
    pub(super) name: String,
    pub(super) unique_name: String,
    pub(super) ordinal: i64,
    pub(super) weight: f64,
    pub(super) attributes_only: Option<Vec<String>>,
}

/// An axis as the engine holds it: each member that is on it once, and
/// the tuples as rows of where their members are.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct WireAxis {
    pub(super) hierarchies: Vec<(String, String)>,
    pub(super) members: Vec<WireMember>,
    /// Members a tuple, and tuples.
    pub(super) width: u32,
    pub(super) len: u32,
    /// For every place of every tuple, in order: the index of its member,
    /// and the two display flags it has there.
    pub(super) places: Vec<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct WireCellset {
    pub(super) database: Option<String>,
    pub(super) cube: String,
    pub(super) axes: Vec<WireAxis>,
    /// The result's columns as they are: written out and read back without
    /// a cell put together on either side.
    pub(super) cells: mdx::Cells,
    pub(super) cell_properties: Option<Vec<String>>,
    /// The positions of the shards it was read of (see `Msg::ReadCells`).
    pub(super) positions: Vec<(u32, u64)>,
}

impl From<CellsetResult> for WireCellset {
    fn from(r: CellsetResult) -> Self {
        WireCellset {
            positions: Vec::new(),
            cell_properties: r.cell_properties,
            database: r.database,
            cube: r.cube,
            axes: r
                .axes
                .into_iter()
                .map(|a| {
                    let (width, len, places) = a.tuples.places();
                    WireAxis {
                        hierarchies: a.hierarchies.iter().map(|(d, h)| (d.name().to_string(), h.clone())).collect(),
                        members: a
                            .tuples
                            .members()
                            .iter()
                            .map(|m| WireMember {
                                dimension: m.dimension.name().to_string(),
                                hierarchy: (&*m.hierarchy).into(),
                                element: m.element,
                                name: (&*m.name).into(),
                                unique_name: (&*m.unique_name).into(),
                                ordinal: m.ordinal,
                                weight: m.weight,
                                attributes_only: m.attributes_only.as_ref().map(|a| (**a).clone()),
                            })
                            .collect(),
                        width: width as u32,
                        len: len as u32,
                        places: places.flat_map(|(member, info, above)| [member, info, above]).collect(),
                    }
                })
                .collect(),
            cells: r.cells,
        }
    }
}

impl WireCellset {
    /// Rebuilds a cellset against this node's (replicated) model.
    pub(super) fn into_result(self, model: &Model) -> Result<CellsetResult> {
        let dim = |name: &str| model.dimension(name).cloned();
        let mut axes = Vec::with_capacity(self.axes.len());
        for a in self.axes {
            let hierarchies =
                a.hierarchies.iter().map(|(d, h)| Ok((dim(d)?, h.clone()))).collect::<Result<Vec<_>>>()?;
            let mut members = Vec::with_capacity(a.members.len());
            for m in a.members {
                members.push(AxisMember {
                    dimension: dim(&m.dimension)?,
                    hierarchy: (&*m.hierarchy).into(),
                    element: m.element,
                    name: (&*m.name).into(),
                    unique_name: (&*m.unique_name).into(),
                    ordinal: m.ordinal,
                    weight: m.weight,
                    attributes_only: m.attributes_only.map(Arc::new),
                });
            }
            if !a.places.len().is_multiple_of(3) {
                return Err(io_err("an axis of a result from another node is cut short"));
            }
            let places = a.places.as_chunks::<3>().0.iter().map(|p| (p[0], p[1], p[2]));
            let tuples = mdx::Tuples::from_places(members, a.width as usize, a.len as usize, places)
                .ok_or_else(|| io_err("an axis of a result from another node names members it does not carry"))?;
            axes.push(AxisResult { hierarchies, tuples });
        }
        Ok(CellsetResult {
            flags_pending: false,
            database: self.database,
            cube: self.cube,
            axes,
            cells: self.cells,
            cell_properties: self.cell_properties,
        })
    }
}

/// Places of cells, one after another, `width` ids each: one block for a
/// read of any number of cells, not one a cell.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Addresses {
    pub(super) width: u32,
    pub(super) ids: Vec<ElementId>,
}

impl Addresses {
    /// The places of one cube's cells (as many ids each).
    pub(super) fn of(rows: &[Vec<ElementId>]) -> Result<Addresses> {
        let width = rows.first().map_or(0, Vec::len);
        if rows.iter().any(|r| r.len() != width) {
            return Err(Error::invalid("cells of one read have different numbers of coordinates"));
        }
        let mut ids = Vec::with_capacity(rows.len() * width);
        for r in rows {
            ids.extend_from_slice(r);
        }
        Ok(Addresses { width: width as u32, ids })
    }

    /// The places as rows (borrowed).
    pub(super) fn rows(&self) -> Result<Vec<&[ElementId]>> {
        let width = self.width as usize;
        if self.ids.is_empty() {
            return Ok(Vec::new());
        }
        if width == 0 || !self.ids.len().is_multiple_of(width) {
            return Err(io_err("places of cells from another node are cut short"));
        }
        Ok(self.ids.chunks_exact(width).collect())
    }

    /// Leaves as places and numbers (`width` ids each).
    pub(super) fn split(leaves: Vec<(Vec<ElementId>, f64)>, width: usize) -> Result<(Addresses, Vec<f64>)> {
        let mut ids = Vec::with_capacity(leaves.len() * width);
        let mut values = Vec::with_capacity(leaves.len());
        for (k, v) in leaves {
            if k.len() != width {
                return Err(Error::WrongArity { expected: width, got: k.len() });
            }
            ids.extend_from_slice(&k);
            values.push(v);
        }
        Ok((Addresses { width: width as u32, ids }, values))
    }

    /// The leaves these are the places of, with their numbers.
    pub(super) fn zip(self, values: Vec<f64>) -> Result<Vec<(Vec<ElementId>, f64)>> {
        let width = self.width as usize;
        if width.checked_mul(values.len()) != Some(self.ids.len()) {
            return Err(io_err("leaves from another node are cut short"));
        }
        if width == 0 {
            return Ok(values.into_iter().map(|v| (Vec::new(), v)).collect());
        }
        Ok(self.ids.chunks_exact(width).map(<[_]>::to_vec).zip(values).collect())
    }
}

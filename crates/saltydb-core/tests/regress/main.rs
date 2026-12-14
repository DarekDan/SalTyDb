//! Regression tests of the engine by area, each module one area. Every
//! expected value is worked out by hand beside it or was read from the
//! reference server, never taken from the engine. A test marked
//! `#[ignore = "defect: ..."]` is a confirmed failure.

use std::path::Path;
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementId, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, Process};

mod backups;
mod catalog_images;
mod cells;
mod concurrency;
mod dimensions;
mod gap_calls;
mod process_calls;
mod processes;
mod queries;
mod recovery;
mod rules;
mod sandboxes;
mod security;
mod shard_writes;
mod spreading;
mod transactions;
mod views;
mod write_integrity;

/// A database in a directory of its own.
pub struct Db {
    pub dir: tempfile::TempDir,
    pub db: Arc<Database>,
}

impl std::ops::Deref for Db {
    type Target = Arc<Database>;
    fn deref(&self) -> &Arc<Database> {
        &self.db
    }
}

pub fn config(dir: &Path) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("R", dir);
    c.storage.sync_mode = SyncMode::Never;
    // (The answers here are the reference server's: texts compare without
    // regard to case there.)
    c.engine.mdx_case_sensitive = false;
    c
}

pub fn open_with(tune: impl FnOnce(&mut DatabaseConfig)) -> Db {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    tune(&mut c);
    let db = Database::open(c).unwrap();
    Db { dir, db }
}

pub fn open() -> Db {
    open_with(|_| {})
}

impl Db {
    /// Shuts the database down and opens it again from its directory.
    pub fn reopen(self) -> Db {
        self.reopen_with(|_| {})
    }

    /// The same with settings.
    pub fn reopen_with(self, tune: impl FnOnce(&mut DatabaseConfig)) -> Db {
        self.db.shutdown().unwrap();
        let Db { dir, db } = self;
        drop(db);
        let mut c = config(dir.path());
        tune(&mut c);
        let db = Database::open(c).unwrap();
        Db { dir, db }
    }
}

pub fn add(dim: &str, hier: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: hier.into(), name: name.into(), element_type: t }
}

pub fn edge(dim: &str, hier: &str, parent: &str, child: &str, weight: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: hier.into(), parent: parent.into(), child: child.into(), weight }
}

pub fn delete(dim: &str, hier: &str, name: &str) -> Op {
    Op::DeleteElement { dimension: dim.into(), hierarchy: hier.into(), name: name.into() }
}

/// Elements written `name`, `name:S` (text), `name:C` (total), separated
/// by spaces; edges `Parent>child` or `Parent>child*weight`.
pub fn elements(dim: &str, hier: &str, names: &str, edges: &str) -> Vec<Op> {
    let mut ops = Vec::new();
    for n in names.split_whitespace() {
        let (n, t) = match n.split_once(':') {
            Some((n, "S")) => (n, ElementType::String),
            Some((n, _)) => (n, ElementType::Consolidated),
            None => (n, ElementType::Numeric),
        };
        ops.push(add(dim, hier, n, t));
    }
    for e in edges.split_whitespace() {
        let (p, rest) = e.split_once('>').unwrap();
        let (c, w) = rest.split_once('*').unwrap_or((rest, "1"));
        ops.push(edge(dim, hier, p, c, w.parse().unwrap()));
    }
    ops
}

pub fn dim(db: &Database, name: &str, names: &str, edges: &str) {
    let mut ops = vec![Op::CreateDimension { name: name.into() }];
    ops.extend(elements(name, "", names, edges));
    db.execute(ops).unwrap();
}

pub fn hierarchy(db: &Database, dim: &str, hier: &str, names: &str, edges: &str) {
    let mut ops = vec![Op::CreateHierarchy { dimension: dim.into(), name: hier.into() }];
    ops.extend(elements(dim, hier, names, edges));
    db.execute(ops).unwrap();
}

pub fn cube(db: &Database, name: &str, dims: &[&str]) {
    db.execute(vec![Op::CreateCube { name: name.into(), dimensions: dims.iter().map(|d| (*d).to_string()).collect() }])
        .unwrap();
}

/// `"Hier::Element"` names an element of another hierarchy.
pub fn specs(at: &[&str]) -> Vec<ElementSpec> {
    at.iter()
        .map(|e| match e.split_once("::") {
            Some((h, e)) => ElementSpec::in_hierarchy(h, e),
            None => ElementSpec::new(*e),
        })
        .collect()
}

#[track_caller]
pub fn put(db: &Database, cube: &str, at: &[&str], v: f64) {
    db.write_cell(cube, &specs(at), v).unwrap();
}

#[track_caller]
pub fn put_s(db: &Database, cube: &str, at: &[&str], v: &str) {
    db.write_cell(cube, &specs(at), v).unwrap();
}

#[track_caller]
pub fn cell(db: &Database, cube: &str, at: &[&str]) -> CellValue {
    db.read_cell(cube, &specs(at)).unwrap()
}

#[track_caller]
pub fn num(db: &Database, cube: &str, at: &[&str]) -> f64 {
    match cell(db, cube, at) {
        CellValue::Number(n) => n,
        CellValue::String(s) => panic!("a string {s:?} at {at:?}"),
    }
}

#[track_caller]
pub fn text(db: &Database, cube: &str, at: &[&str]) -> String {
    match cell(db, cube, at) {
        CellValue::String(s) => s,
        CellValue::Number(n) => panic!("a number {n} at {at:?}"),
    }
}

/// The ids of a cell's elements.
pub fn ids(db: &Database, cube: &str, at: &[&str]) -> Vec<ElementId> {
    let model = db.model();
    model.resolve(model.cube(cube).unwrap(), &specs(at)).unwrap()
}

/// Sets rules that must compile.
#[track_caller]
pub fn rules(db: &Database, cube: &str, text: &str) {
    let model = db.model();
    let errors = saltydb_core::rules::check(text, &model, model.cube(cube).unwrap());
    assert!(errors.is_empty(), "rules do not compile: {errors:?}");
    db.execute(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]).unwrap();
}

pub fn try_query(db: &Database, q: &str) -> saltydb_core::Result<mdx::CellsetResult> {
    let model = db.model();
    let query = mdx::parse_query(q)?;
    mdx::execute(&model, &query, MdxOptions::default(), &AllowAll)
}

#[track_caller]
pub fn query(db: &Database, q: &str) -> mdx::CellsetResult {
    try_query(db, q).unwrap_or_else(|e| panic!("{e}: {q}"))
}

/// The values of a query as text: numbers plain, text in quotes, empty cells `-`.
#[track_caller]
pub fn values(db: &Database, q: &str) -> String {
    query(db, q)
        .cells
        .iter()
        .map(|c| match &c.value {
            _ if c.is_null => "-".to_string(),
            CellValue::Number(n) => format!("{}", (n * 1e9).round() / 1e9),
            CellValue::String(s) => format!("'{s}'"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The member names of an axis, tuples separated by spaces.
#[track_caller]
pub fn axis(db: &Database, q: &str, n: usize) -> String {
    let r = query(db, q);
    let mut out = Vec::new();
    for t in r.axes[n].tuples.iter() {
        out.push(t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|"));
    }
    out.join(" ")
}

#[track_caller]
pub fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() <= 1e-9 * expected.abs().max(1.0), "{actual} is not {expected}");
}

pub fn env(dir: &Path) -> ti::Env {
    ti::Env {
        file_root: dir.to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    }
}

pub fn prolog(code: &str) -> Process {
    let mut p = Process::new("zProc");
    p.prolog = code.into();
    p
}

#[track_caller]
pub fn run(db: &Db, p: &Process) -> ti::Outcome {
    ti::execute_definition(&db.db, p, &[], &env(db.dir.path())).unwrap()
}

/// Runs a process that must end well.
#[track_caller]
pub fn run_ok(db: &Db, code: &str) {
    let o = run(db, &prolog(code));
    assert_eq!(o.status, ti::Status::CompletedSuccessfully, "{:?}", o.log.map(|l| l.lines));
}

/// A cube `C` of `A` (Tot{a, b, c*-1}) and `M` (v, w, s text, vw{v, w}).
pub fn small() -> Db {
    let db = open();
    dim(&db, "A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1");
    dim(&db, "M", "v w s:S vw:C", "vw>v vw>w");
    cube(&db, "C", &["A", "M"]);
    db
}

/// The error of a change that must fail, as text.
#[track_caller]
pub fn refused<T>(r: saltydb_core::Result<T>) -> saltydb_core::Error {
    match r {
        Ok(_) => panic!("accepted"),
        Err(e) => e,
    }
}

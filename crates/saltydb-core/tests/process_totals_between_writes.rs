//! A process that writes a cell and reads totals of the same cube, over
//! and over: the totals are brought up to date from the cells written
//! (not summed from their leaves every time) and must be what summing
//! them whole gives, to the bit.

use std::collections::HashMap;
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::{Database, DatabaseConfig, ElementType, Op};
use saltydb_ti::{self as ti, Process, Status};

const ITEMS: usize = 40;
const DAYS: usize = 10;

fn add(d: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
}

fn edge(d: &str, parent: &str, child: &str, weight: f64) -> Op {
    Op::AddEdge { dimension: d.into(), hierarchy: String::new(), parent: parent.into(), child: child.into(), weight }
}

/// `Stock` over items (`All`, `Net`: odd items taken away, `Half`: half
/// of the first ten), days (`All Days`) and measures (`Qty`, a text
/// `Note`); `Seen` over `steps` steps and three kinds.
fn open(dir: &std::path::Path, steps: usize) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("T", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Item".into() }];
    for i in 0..ITEMS {
        ops.push(add("Item", &format!("i{i}"), ElementType::Numeric));
    }
    for total in ["All", "Net", "Half"] {
        ops.push(add("Item", total, ElementType::Consolidated));
    }
    for i in 0..ITEMS {
        let name = format!("i{i}");
        ops.push(edge("Item", "All", &name, 1.0));
        ops.push(edge("Item", "Net", &name, if i % 2 == 0 { 1.0 } else { -1.0 }));
        if i < 10 {
            ops.push(edge("Item", "Half", &name, 0.5));
        }
    }
    ops.push(Op::CreateDimension { name: "Day".into() });
    for d in 0..DAYS {
        ops.push(add("Day", &format!("d{d}"), ElementType::Numeric));
    }
    ops.push(add("Day", "All Days", ElementType::Consolidated));
    for d in 0..DAYS {
        ops.push(edge("Day", "All Days", &format!("d{d}"), 1.0));
    }
    ops.push(Op::CreateDimension { name: "Measure".into() });
    ops.push(add("Measure", "Qty", ElementType::Numeric));
    ops.push(add("Measure", "Note", ElementType::String));
    ops.push(Op::CreateDimension { name: "Step".into() });
    for s in 0..steps {
        ops.push(add("Step", &format!("s{s}"), ElementType::Numeric));
    }
    ops.push(Op::CreateDimension { name: "Kind".into() });
    for k in ["A", "B", "C"] {
        ops.push(add("Kind", k, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Day".into(), "Measure".into()] });
    ops.push(Op::CreateCube { name: "Seen".into(), dimensions: vec!["Step".into(), "Kind".into()] });
    db.execute(ops).unwrap();
    db
}

fn run(db: &Database, dir: &std::path::Path, code: &str) -> ti::Outcome {
    let env = ti::Env {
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
    };
    let mut p = Process::new("Totals");
    p.prolog = code.into();
    ti::execute_definition(db, &p, &[], &env).unwrap()
}

fn number(db: &Database, cube: &str, coords: &[&str]) -> f64 {
    let coords: Vec<_> = coords.iter().map(|c| (*c).into()).collect();
    db.read_cell(cube, &coords).unwrap().as_number().unwrap()
}

/// What the process saw at each step, as it wrote it to `Seen` at its end.
fn seen(db: &Database, steps: usize) -> Vec<[u64; 3]> {
    (0..steps)
        .map(|s| {
            let s = format!("s{s}");
            ["A", "B", "C"].map(|k| number(db, "Seen", &[&s, k]).to_bits())
        })
        .collect()
}

/// The totals read after every write are kept in arrays and written to
/// `Seen` when the writes are done (a write to another cube in between
/// would take the writes of `Stock` another way).
const KEEP: &str = "
  ArrayPushN(a, CellGetN('Stock', 'All', 'All Days', 'Qty'));
  ArrayPushN(b, CellGetN('Stock', 'Net', 'All Days', 'Qty'));
  ArrayPushN(c, CellGetN('Stock', 'Half', 'd1', 'Qty'));";
const WRITE_SEEN: &str = "
k = 1;
WHILE(k <= ArraySize(a));
  s = 's' | NumberToString(k - 1);
  CellPutN(ArrayGetN(a, k), 'Seen', s, 'A');
  CellPutN(ArrayGetN(b, k), 'Seen', s, 'B');
  CellPutN(ArrayGetN(c, k), 'Seen', s, 'C');
  k = k + 1;
END;";

#[test]
fn totals_read_between_writes_are_the_sums_of_the_cells() {
    const STEPS: usize = 3000;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), STEPS);
    // Whole numbers: every sum is exact, whatever the order. Halfway, more
    // writes than are listed go by without a total read.
    let code = format!(
        "a = ArrayCreateN(); b = ArrayCreateN(); c = ArrayCreateN();
i = 0;
WHILE(i < {STEPS});
  item = 'i' | NumberToString(MOD(i * 7, {ITEMS}));
  day = 'd' | NumberToString(MOD(i * 3, {DAYS}));
  IF(MOD(i, 50) = 49);
    CellIncrementN(i, 'Stock', item, day, 'Qty');
  ELSE;
    CellPutN(MOD(i, 13) - 4, 'Stock', item, day, 'Qty');
  ENDIF;
  IF(i = 1500);
    j = 0;
    WHILE(j < 5000);
      CellPutN(j, 'Stock', 'i' | NumberToString(MOD(j, {ITEMS})), 'd' | NumberToString(MOD(j, 7)), 'Qty');
      j = j + 1;
    END;
  ENDIF;{KEEP}
  i = i + 1;
END;{WRITE_SEEN}"
    );
    let out = run(&db, dir.path(), &code);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    let mut cells: HashMap<(usize, usize), f64> = HashMap::new();
    let totals = |cells: &HashMap<(usize, usize), f64>| {
        let mut t = [0.0f64; 3];
        for (&(i, d), &v) in cells {
            t[0] += v;
            t[1] += if i % 2 == 0 { v } else { -v };
            if i < 10 && d == 1 {
                t[2] += 0.5 * v;
            }
        }
        t.map(f64::to_bits)
    };
    let got = seen(&db, STEPS);
    for i in 0..STEPS {
        let at = ((i * 7) % ITEMS, (i * 3) % DAYS);
        if i % 50 == 49 {
            *cells.entry(at).or_default() += i as f64;
        } else {
            cells.insert(at, (i % 13) as f64 - 4.0);
        }
        if i == 1500 {
            for j in 0..5000 {
                cells.insert((j % ITEMS, j % 7), j as f64);
            }
        }
        assert_eq!(got[i], totals(&cells), "step {i}");
    }
    // What was committed is what the run last saw.
    let last = totals(&cells);
    assert_eq!(number(&db, "Stock", &["All", "All Days", "Qty"]).to_bits(), last[0]);
    assert_eq!(number(&db, "Stock", &["Net", "All Days", "Qty"]).to_bits(), last[1]);
    assert_eq!(number(&db, "Stock", &["Half", "d1", "Qty"]).to_bits(), last[2]);
}

#[test]
fn totals_brought_up_to_date_are_the_totals_summed_whole() {
    const STEPS: usize = 2500;
    // Fractions that do not add exactly. The second run writes a text cell
    // before every read: nothing can be brought up to date over that, so
    // every total there is summed from its leaves.
    let code = |whole: bool| {
        format!(
            "a = ArrayCreateN(); b = ArrayCreateN(); c = ArrayCreateN();
i = 0;
WHILE(i < {STEPS});
  item = 'i' | NumberToString(MOD(i * 11, {ITEMS}));
  day = 'd' | NumberToString(MOD(i * 7, {DAYS}));
  IF(MOD(i, 4) = 3);
    CellPutN(0, 'Stock', item, day, 'Qty');
  ELSE;
    CellPutN(i * 1.1 + 1 / 3 - MOD(i, 17) * 1000000.7, 'Stock', item, day, 'Qty');
  ENDIF;
  {}{KEEP}
  i = i + 1;
END;{WRITE_SEEN}",
            if whole { "CellPutS('n' | NumberToString(i), 'Stock', 'i0', 'd0', 'Note');" } else { "" }
        )
    };
    let mut runs = Vec::new();
    for whole in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), STEPS);
        let out = run(&db, dir.path(), &code(whole));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
        let mut got = seen(&db, STEPS);
        // The totals a new reader works out from the committed cells.
        got.push([
            number(&db, "Stock", &["All", "All Days", "Qty"]).to_bits(),
            number(&db, "Stock", &["Net", "All Days", "Qty"]).to_bits(),
            number(&db, "Stock", &["Half", "d1", "Qty"]).to_bits(),
        ]);
        runs.push(got);
    }
    assert!(runs[0].iter().any(|t| f64::from_bits(t[0]).fract() != 0.0));
    for (step, (kept, whole)) in runs[0].iter().zip(&runs[1]).enumerate() {
        assert_eq!(kept, whole, "step {step}");
    }
    assert_eq!(runs[0][STEPS - 1], runs[0][STEPS], "the last totals seen are the totals committed");
}

#[test]
fn increments_alone_and_a_run_that_fails_leave_the_totals_right() {
    const STEPS: usize = 600;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), STEPS);
    let body = format!(
        "a = ArrayCreateN(); b = ArrayCreateN(); c = ArrayCreateN();
i = 0;
WHILE(i < {STEPS});
  CellIncrementN(i + 1, 'Stock', 'i' | NumberToString(MOD(i, 12)), 'd1', 'Qty');{KEEP}
  i = i + 1;
END;"
    );
    // Rolled back: nothing of it is there, also no total it had kept.
    let out = run(&db, dir.path(), &format!("{body}\nProcessRollback;"));
    assert_eq!(out.status, Status::RollbackCalled);
    assert_eq!(number(&db, "Stock", &["All", "All Days", "Qty"]), 0.0);
    let out = run(&db, dir.path(), &format!("{body}{WRITE_SEEN}"));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    let got = seen(&db, STEPS);
    let (mut all, mut net, mut half) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..STEPS {
        let v = (i + 1) as f64;
        all += v;
        net += if (i % 12) % 2 == 0 { v } else { -v };
        if i % 12 < 10 {
            half += 0.5 * v;
        }
        assert_eq!(got[i], [all, net, half].map(f64::to_bits), "step {i}");
    }
    assert_eq!(number(&db, "Stock", &["All", "All Days", "Qty"]), all);
}

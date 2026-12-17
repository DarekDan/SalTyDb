//! Publishing a sandbox ([`Op::PublishSandbox`]): what it comes to, worked
//! out into the writes and the discard that are logged.

use super::*;

impl Database {
    /// `ops` on a cluster (see `execute_clustered`). A publish among them
    /// (it comes to its discard too: not cells alone) is worked out on this
    /// node's model as it is sent. A cell a rule came to calculate before
    /// the writes were checked, here or as a shard's leader prepared them,
    /// refuses them (see `commit_two_phase`): worked out again, on the
    /// model as it is then.
    pub(super) fn execute_on_cluster(&self, ops: Vec<Op>, cells_only: bool, catalog: bool) -> Result<u64> {
        if !ops.iter().any(|o| matches!(o, Op::PublishSandbox { .. })) {
            return self.execute_clustered(ops, cells_only, catalog);
        }
        for attempt in 0.. {
            let (resolved, left) = self.routed(|| publish_resolved(&self.model(), ops.clone()))?;
            #[cfg(test)]
            if let Some(meanwhile) = transaction::PUBLISH_RESOLVED.with(|h| h.borrow_mut().take()) {
                meanwhile(self);
            }
            match self.execute_clustered(resolved, cells_only, catalog) {
                Err(Error::RuleApplies(_) | Error::StringCellUpdate(_)) if attempt < 16 => continue,
                done => {
                    if done.is_ok() {
                        report_left_out(left);
                    }
                    return done;
                }
            }
        }
        unreachable!("the attempts end in a return")
    }
}

/// `ops` with each `PublishSandbox` worked out on `model` into the writes
/// and the discard it comes to (what a cluster's groups take: see
/// [`Op::PublishSandbox`]), and the lines that say what it left out. On
/// a cluster the cells a rule calculates are decided on this node's model
/// as the publish is sent, not under a hold of the groups. A cell a rule
/// has come to calculate by the time this node checks the writes, or by
/// the time its shard's leader prepares them (`Database::validate_prepared`),
/// refuses them (`execute` then works the publish out again; a
/// transaction's publish fails whole, as a write of the cell does). A cell
/// whose rule stopped meanwhile stays left out.
pub(super) fn publish_resolved(model: &Model, ops: Vec<Op>) -> Result<(Vec<Op>, Vec<String>)> {
    if !ops.iter().any(|o| matches!(o, Op::PublishSandbox { .. })) {
        return Ok((ops, Vec::new()));
    }
    let (mut out, mut left_out) = (Vec::with_capacity(ops.len() + 1), Vec::new());
    for op in ops {
        match op {
            Op::PublishSandbox { owner, name, at_revision } => {
                let (resolved, left) = stage::publish_ops(model, &owner, &name, at_revision)?;
                left_out.extend(left);
                out.extend(resolved);
            }
            op => out.push(op),
        }
    }
    Ok((out, left_out))
}

/// Says what a publish or a merge of a sandbox left out for a rule (see
/// [`publish_ops`]): in the server's log, and among
/// `Database::shard_writes_left_out`.
pub fn report_left_out(lines: Vec<String>) {
    for line in lines {
        tracing::info!("{line}");
        left_out(line);
    }
}

/// What the publishes among `ops`, worked out on `model`, depend on beside
/// the cells they write and the sandboxes' contents (a commit compares the
/// count of writes into sandboxes): the model's generation (rules,
/// dimensions, attributes, locks, elements gone), each sandbox's revision,
/// and per cube it changed what whether a rule calculates its cells
/// depends on (`rules::applies_stamp`: the cube's data and that of the
/// cubes its rules lead to). Equal on two models, the publishes come to
/// the same writes on both. `None` where that cannot be known: a cube
/// whose rules read the clock, compute a cube's name or read other nodes,
/// a sandbox or cube that is gone, and operations beside the publishes
/// other than cell writes (a model change staged before a publish changes
/// what it is worked out on).
pub(super) fn publish_inputs(model: &Model, ops: &[Op]) -> Option<Vec<u64>> {
    let only = |o: &Op| matches!(o, Op::PublishSandbox { .. } | Op::WriteCells { .. } | Op::IncrementCells { .. });
    if !ops.iter().all(only) {
        return None;
    }
    let mut inputs = vec![model.generation];
    for op in ops {
        let Op::PublishSandbox { owner, name, .. } = op else { continue };
        let s = model.sandbox(owner, name)?;
        inputs.push(s.revision());
        for cube in s.cubes() {
            inputs.push(crate::rules::applies_stamp(model, model.cube(&cube).ok()?)?);
        }
    }
    Some(inputs)
}

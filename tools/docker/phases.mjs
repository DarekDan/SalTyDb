// The faults of a chaos run as spans of time, and how a request is judged
// against them (cluster-chaos.mjs). A request is judged by every fault in
// force at any time while it ran, not by the one in force when its answer
// came: one sent to a node just as that node was cut off, and answered
// after the fault and the time that follows it were over, was kept waiting
// by the fault, not in a calm cluster.

export class Phases {
  constructor() {
    this.spans = [];
  }

  /// A fault begins at `at`; its nodes are named once chosen (`span.nodes`).
  begin(name, at) {
    const span = { name, nodes: new Set(), from: at, to: Infinity };
    this.spans.push(span);
    return span;
  }

  /// The fault, and the time that follows it (elections, catching up), is over.
  end(span, at) {
    span.to = at;
  }

  /// The faults in force at any time from `from` to `to`.
  during(from, to) {
    return this.spans.filter(s => s.from <= to && s.to >= from);
  }

  /// A request through `node` that ran from `from` to `to`: under which
  /// fault it is counted, whether it went through a node at fault (which
  /// may keep its own clients waiting: it cannot know), and the faults it
  /// ran through, by name.
  judge(node, from, to) {
    const spans = this.during(from, to);
    if (!spans.length) return { label: 'none', atFault: false, phase: 'none' };
    const at = spans.find(s => s.nodes.has(node));
    const span = at ?? spans[0];
    return {
      label: `${span.name}, through ${at ? 'the node at fault' : 'another node'}`,
      atFault: Boolean(at),
      phase: spans.map(s => s.name).join("' and '"),
    };
  }
}

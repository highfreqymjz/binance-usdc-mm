use crate::joint::belief_qvi::{FlowSpec, JointLaw};

/// Whether the released flow structurally supports the public batch.
pub(super) fn supports_receipt(
    law: &JointLaw,
    mode: usize,
    flow: &FlowSpec,
    signature: &str,
    label: Option<&str>,
) -> bool {
    let kinds = crate::observation::kinds(signature);
    let Some(label) = label else {
        return super::conditioning_only(kinds);
    };
    let events = || {
        law.events_of(mode)
            .map(|(_, e)| e)
            .filter(|e| e.flow == flow.id)
    };
    // The parametric FIFO generates the public sweeps at run time
    // (`Model::live_sweep_jumps`), labelled `tb:v{bin}` (channel 0) and
    // `ts:v{bin}` (channel 1) over its own quantity bins, in its flow.
    let fifo_label = law.fifo.as_ref().is_some_and(|fifo| {
        fifo.flow == flow.id
            && [("tb:v", 0usize), ("ts:v", 1usize)].iter().any(|(prefix, channel)| {
                label
                    .strip_prefix(prefix)
                    .and_then(|bin| bin.parse::<usize>().ok())
                    .is_some_and(|bin| fifo.cells.get(*channel).is_some_and(|cells| bin < cells.len()))
            })
    });
    match kinds.split('+').filter(|k| *k == "trade").count() {
        1 => fifo_label,
        0 => {
            let mut rows = flow
                .observations
                .iter()
                .filter(|m| crate::joint::belief_qvi::observed_joint_label(&m.label) == label)
                .peekable();
            rows.peek().is_some()
                && rows.all(|m| {
                    !events().any(|e| e.label == m.label)
                        && law
                            .other_events
                            .iter()
                            .any(|e| e.mode == mode && e.flow == flow.id && e.label == m.label)
                })
        }
        _ => false,
    }
}

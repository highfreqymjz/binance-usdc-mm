//! Finite overapproximation of command identity locations on all FSP paths.
//! Guards and rates may remove paths from this abstraction. They never add a
//! command location outside the catalog transports followed here.
use super::*;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSupport {
    modes: Vec<usize>,
    commands: Vec<IdentitySupport>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentitySupport {
    binding: JointCommandBinding,
    locations: Vec<(usize, usize)>,
    may_be_absent: bool,
}

struct Edge {
    source: usize,
    destination: usize,
    commands: Vec<Option<usize>>,
}

impl CommandSupport {
    pub(crate) fn seed(
        prior: &JointPosterior,
        proof: Option<&projection::FilteredFspEnclosure>,
    ) -> Result<Option<Self>> {
        if let Some(proof) = proof {
            if let Some(support) = &proof.command_support {
                support.covers(&proof.retained)?;
                return Ok(Some(support.clone()));
            }
            if proof.omitted_weight.upper > 0.0 {
                return Ok(None);
            }
            return Self::from_cells(prior, &proof.retained).map(Some);
        }
        let cells = prior
            .branches
            .iter()
            .filter(|b| b.mass > 0.0)
            .map(|b| ConditionalCmeState::from_branch(b.clone(), Interval::point(b.mass)))
            .collect::<Vec<_>>();
        Self::from_cells(prior, &cells).map(Some)
    }

    pub(crate) fn from_cells(
        prior: &JointPosterior,
        cells: &[ConditionalCmeState],
    ) -> Result<Self> {
        let live = cells
            .iter()
            .filter(|c| c.mass.upper > 0.0)
            .collect::<Vec<_>>();
        let mut support = Self {
            modes: Vec::new(),
            commands: Vec::new(),
        };
        for binding in prior
            .known_commands
            .iter()
            .chain(live.iter().flat_map(|c| &c.commands))
        {
            if let Some(old) = support
                .commands
                .iter()
                .find(|c| c.binding.identity == binding.identity)
            {
                if &old.binding != binding {
                    return Err("command support identity has inconsistent bindings".into());
                }
            } else {
                support.commands.push(IdentitySupport {
                    binding: binding.clone(),
                    locations: Vec::new(),
                    may_be_absent: false,
                });
            }
        }
        for cell in live {
            insert(&mut support.modes, cell.state.mode);
            for command in &mut support.commands {
                if let Some(index) = cell
                    .commands
                    .iter()
                    .position(|c| c.identity == command.binding.identity)
                {
                    insert(&mut command.locations, (cell.state.mode, index));
                } else {
                    command.may_be_absent = true;
                }
            }
        }
        support.covers(cells)?;
        Ok(support)
    }

    /// Close every seed mode and identity under arbitrary hidden physical
    /// jumps. This also covers trajectories omitted by Poisson truncation.
    pub(super) fn hidden(mut self, kernel: &JointKernel<'_>, flow: &str) -> Result<Self> {
        self.validate(kernel.law)?;
        let mut queue = VecDeque::from(self.modes.clone());
        let mut edges = Vec::new();
        while let Some(mode) = queue.pop_front() {
            let spec = kernel
                .model
                .modes
                .get(mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == flow))
                .ok_or("command support hidden flow missing")?;
            for (_, event) in kernel.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                let mark = spec
                    .observations
                    .iter()
                    .find(|m| m.label == event.label)
                    .ok_or("command support physical reset missing")?;
                if insert(&mut self.modes, mark.reset.mode) {
                    queue.push_back(mark.reset.mode);
                }
                edges.push(Edge {
                    source: mode,
                    destination: mark.reset.mode,
                    commands: event.destination_commands.clone(),
                });
            }
        }
        for command in &mut self.commands {
            let mut queue = VecDeque::from(command.locations.clone());
            while let Some((mode, index)) = queue.pop_front() {
                for edge in edges.iter().filter(|e| e.source == mode) {
                    let mut present = false;
                    for (next, from) in edge.commands.iter().enumerate() {
                        if *from == Some(index) {
                            present = true;
                            if insert(&mut command.locations, (edge.destination, next)) {
                                queue.push_back((edge.destination, next));
                            }
                        }
                    }
                    command.may_be_absent |= !present;
                }
            }
        }
        self.validate(kernel.law)?;
        Ok(self)
    }

    pub(super) fn receipt(
        &self,
        kernel: &JointKernel<'_>,
        flow: &str,
        delivery: Option<DeliveryPacket<'_>>,
        label: &str,
    ) -> Result<Self> {
        use super::super::super::parametric::CatalogTransport;
        let mut edges = Vec::new();
        for &mode in &self.modes {
            if let Some(packet) = delivery {
                // Public/fill-only delivery preserves commands. A queried
                // terminal can also be a no-op on the command vector.
                edges.push(Edge::identity(kernel.law, mode)?);
                if let DeliveryPacket::Private(_, Some(completion)) = packet {
                    for command in &self.commands {
                        let target = command
                            .binding
                            .target
                            .as_ref()
                            .into_iter()
                            .chain(command.binding.result.as_ref());
                        if !target.into_iter().any(|order| {
                            matches!(&order.key, JointOrderIdentity::Canonical(key) if key == &completion.order)
                        }) {
                            continue;
                        }
                        for &(_, index) in command.locations.iter().filter(|(m, _)| *m == mode) {
                            let mut transport =
                                CatalogTransport::from_mode(&kernel.law.catalog[mode]);
                            // Guards and action kind can exclude these edges.
                            // Keeping all successful confirmations is conservative.
                            if transport.confirm(index).is_err() {
                                continue;
                            }
                            if let Some(destination) = kernel.law.catalog.iter().position(|m| {
                                m.inventory_lots == transport.state.inventory_lots
                                    && m.sides == transport.state.sides
                                    && m.commands == transport.state.commands
                            }) {
                                edges.push(Edge {
                                    source: mode,
                                    destination,
                                    commands: transport.destination_commands,
                                });
                            }
                        }
                    }
                }
            } else {
                let spec = kernel
                    .model
                    .modes
                    .get(mode)
                    .and_then(|m| m.flows.iter().find(|f| f.id == flow))
                    .ok_or("command support receipt flow missing")?;
                for event in kernel.law.other_events.iter().filter(|e| {
                    e.mode == mode
                        && e.flow == flow
                        && observed_joint_label(&e.label) == observed_joint_label(label)
                }) {
                    let mark = spec
                        .observations
                        .iter()
                        .find(|m| m.label == event.label)
                        .ok_or("command support receipt reset missing")?;
                    edges.push(Edge {
                        source: mode,
                        destination: mark.reset.mode,
                        commands: event.destination_commands.clone(),
                    });
                }
            }
        }
        let next = self.mapped(&edges);
        next.validate(kernel.law)?;
        Ok(next)
    }

    /// Totality is required at every possible location of the active identity.
    /// Finding bindings for catalog statuses alone cannot establish this.
    pub(crate) fn local_step(
        &self,
        law: &JointLaw,
        identity: &JointCommandIdentity,
        status: crate::engine::CommandStatus,
    ) -> Result<Self> {
        self.validate(law)?;
        let active = self
            .commands
            .iter()
            .find(|c| &c.binding.identity == identity)
            .ok_or("omitted local command identity is unproved")?;
        if active.may_be_absent || self.modes.is_empty() {
            return Err("omitted local command can be absent".into());
        }
        let mut edges = Vec::new();
        for &(mode, index) in &active.locations {
            let binding = law
                .local_execution
                .iter()
                .find(|b| b.mode == mode && b.command == index && b.status == status)
                .ok_or("omitted local command phase map is incomplete")?;
            edges.push(Edge {
                source: mode,
                destination: binding.reset.mode,
                commands: binding.destination_commands.clone(),
            });
        }
        let next = self.mapped(&edges);
        next.validate(law)?;
        Ok(next)
    }

    fn mapped(&self, edges: &[Edge]) -> Self {
        let mut next = Self {
            modes: Vec::new(),
            commands: Vec::new(),
        };
        for edge in edges {
            insert(&mut next.modes, edge.destination);
        }
        for command in &self.commands {
            let mut mapped = IdentitySupport {
                binding: command.binding.clone(),
                locations: Vec::new(),
                may_be_absent: command.may_be_absent,
            };
            for &(mode, index) in &command.locations {
                for edge in edges.iter().filter(|e| e.source == mode) {
                    let mut present = false;
                    for (destination, from) in edge.commands.iter().enumerate() {
                        if *from == Some(index) {
                            present = true;
                            insert(&mut mapped.locations, (edge.destination, destination));
                        }
                    }
                    mapped.may_be_absent |= !present;
                }
            }
            next.commands.push(mapped);
        }
        next
    }

    pub(crate) fn validate(&self, law: &JointLaw) -> Result<()> {
        if self.modes.windows(2).any(|p| p[0] >= p[1])
            || self.modes.iter().any(|m| *m >= law.catalog.len())
        {
            return Err("invalid command support modes".into());
        }
        for (ordinal, command) in self.commands.iter().enumerate() {
            if self.commands[..ordinal]
                .iter()
                .any(|c| c.binding.identity == command.binding.identity)
                || command.locations.windows(2).any(|p| p[0] >= p[1])
                || command.locations.iter().any(|(mode, index)| {
                    !self.modes.contains(mode)
                        || law
                            .catalog
                            .get(*mode)
                            .is_none_or(|m| *index >= m.commands.len())
                })
                || (!command.may_be_absent
                    && self
                        .modes
                        .iter()
                        .any(|mode| !command.locations.iter().any(|(m, _)| m == mode)))
            {
                return Err("invalid command identity location support".into());
            }
        }
        Ok(())
    }

    pub(crate) fn covers(&self, cells: &[ConditionalCmeState]) -> Result<()> {
        for cell in cells.iter().filter(|c| c.mass.upper > 0.0) {
            if !self.modes.contains(&cell.state.mode) {
                return Err("command support omits a retained mode".into());
            }
            for (index, binding) in cell.commands.iter().enumerate() {
                if !self.commands.iter().any(|c| {
                    c.binding == *binding && c.locations.contains(&(cell.state.mode, index))
                }) {
                    return Err("command support omits a retained identity".into());
                }
            }
            for command in self.commands.iter().filter(|c| !c.may_be_absent) {
                if !cell.commands.iter().any(|c| c == &command.binding) {
                    return Err("command support presence contradicts retained state".into());
                }
            }
        }
        Ok(())
    }
}

impl Edge {
    fn identity(law: &JointLaw, mode: usize) -> Result<Self> {
        let count = law
            .catalog
            .get(mode)
            .ok_or("command support mode missing")?
            .commands
            .len();
        Ok(Self {
            source: mode,
            destination: mode,
            commands: (0..count).map(Some).collect(),
        })
    }
}

fn insert<T: Ord>(values: &mut Vec<T>, value: T) -> bool {
    match values.binary_search(&value) {
        Ok(_) => false,
        Err(index) => {
            values.insert(index, value);
            true
        }
    }
}

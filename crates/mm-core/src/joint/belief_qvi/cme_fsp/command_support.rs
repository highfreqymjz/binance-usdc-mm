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
    /// Joint configurations retain order identity and command correlations.
    /// Legacy support can still prove local phase maps. New command bundles
    /// require this complete, inductively transported configuration set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configurations: Option<Vec<ExecutionConfiguration>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentitySupport {
    binding: JointCommandBinding,
    locations: Vec<(usize, usize)>,
    may_be_absent: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionConfiguration {
    mode: usize,
    orders: Vec<Option<JointOrderBinding>>,
    commands: Vec<JointCommandBinding>,
}

struct Edge {
    source: usize,
    destination: usize,
    commands: Vec<Option<usize>>,
    slots: Vec<Option<usize>>,
    activation: Option<usize>,
    install_orders: bool,
}

impl CommandSupport {
    pub(crate) fn seed(
        prior: &JointPosterior,
        proof: Option<&projection::FilteredFspEnclosure>,
    ) -> Result<Option<Self>> {
        if let Some(proof) = proof {
            if let Some(support) = &proof.command_support {
                support.covers(&proof.retained)?;
                if support.configurations.is_none() && proof.omitted_weight.upper == 0.0 {
                    return Self::from_cells(prior, &proof.retained).map(Some);
                }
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
            configurations: Some(Vec::new()),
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
            let configuration = ExecutionConfiguration::from_cell(cell);
            let configurations = support.configurations.as_mut().unwrap();
            if !configurations.contains(&configuration) {
                configurations.push(configuration);
            }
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
    pub(super) fn hidden(mut self, kernel: &JointKernel<'_>, flow: &str, unobserved: bool) -> Result<Self> {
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
                    slots: event.destination_slots.clone(),
                    activation: None,
                    install_orders: false,
                });
            }
            if unobserved {
                for event in kernel.law.other_events.iter().filter(|e| e.mode == mode && e.flow == flow) {
                    let mark = spec.observations.iter().find(|m| m.label == event.label)
                        .ok_or("command support unobserved reset missing")?;
                    if insert(&mut self.modes, mark.reset.mode) {
                        queue.push_back(mark.reset.mode);
                    }
                    edges.push(Edge {
                        source: mode,
                        destination: mark.reset.mode,
                        commands: event.destination_commands.clone(),
                        slots: event.destination_slots.clone(),
                        activation: None,
                        install_orders: true,
                    });
                }
            }
        }
        // Activation can install an amended generation without changing mode.
        for activation in &kernel.law.command_activations {
            if self.modes.contains(&activation.mode) {
                let mut edge = Edge::identity(kernel.law, activation.mode)?;
                edge.activation = Some(activation.command);
                edges.push(edge);
            }
        }
        if let Some(configurations) = &mut self.configurations {
            let mut keys = configurations
                .iter()
                .map(serde_json::to_vec)
                .collect::<std::result::Result<std::collections::BTreeSet<_>, _>>()
                .map_err(|e| e.to_string())?;
            let mut position = 0;
            while position < configurations.len() {
                let source = configurations[position].clone();
                for edge in edges.iter().filter(|edge| edge.source == source.mode) {
                    let next = source.mapped(kernel.law, edge)?;
                    let key = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
                    if keys.insert(key) {
                        if configurations.len() >= kernel.law.maximum_branches {
                            return Err(qvi::COMPUTE_DEADLINE.into());
                        }
                        configurations.push(next);
                    }
                }
                position += 1;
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
        if let Some(packet) = delivery {
            return match packet {
                DeliveryPacket::Private(_, Some(completion)) => self.terminal(kernel.law, completion),
                _ => Ok(self.clone()),
            };
        }
        let mut edges = Vec::new();
        for &mode in &self.modes {
            let spec = kernel.model.modes.get(mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == flow))
                .ok_or("command support receipt flow missing")?;
            for event in kernel.law.other_events.iter().filter(|e| {
                e.mode == mode && e.flow == flow
                    && observed_joint_label(&e.label) == observed_joint_label(label)
            }) {
                let mark = spec.observations.iter().find(|m| m.label == event.label)
                    .ok_or("command support receipt reset missing")?;
                edges.push(Edge {
                    source: mode,
                    destination: mark.reset.mode,
                    commands: event.destination_commands.clone(),
                    slots: event.destination_slots.clone(),
                    activation: None,
                    install_orders: true,
                });
            }
        }
        let next = self.mapped(kernel.law, &edges)?;
        next.validate(kernel.law)?;
        Ok(next)
    }

    pub(in crate::joint::belief_qvi) fn terminal(
        &self,
        law: &JointLaw,
        completion: &DeliveredCommandCompletion,
    ) -> Result<Self> {
        use super::super::super::parametric::CatalogTransport;
        let mut edges = Vec::new();
        for &mode in &self.modes {
            // An already queried terminal may leave the command vector intact.
            edges.push(Edge::identity(law, mode)?);
            for command in &self.commands {
                let target = command.binding.target.iter().chain(&command.binding.result);
                if !target.into_iter().any(|order| {
                    matches!(&order.key, JointOrderIdentity::Canonical(key) if key == &completion.order)
                }) {
                    continue;
                }
                for &(_, index) in command.locations.iter().filter(|(m, _)| *m == mode) {
                    let mut transport = CatalogTransport::from_mode(&law.catalog[mode]);
                    // Guards can exclude these edges; keeping them is conservative.
                    if transport.confirm(index).is_err() {
                        continue;
                    }
                    if let Some(destination) = law.catalog.iter().position(|m| {
                        m.inventory_lots == transport.state.inventory_lots
                            && m.sides == transport.state.sides
                            && m.commands == transport.state.commands
                    }) {
                        edges.push(Edge {
                            source: mode,
                            destination,
                            commands: transport.destination_commands,
                            slots: transport.destination_slots,
                            activation: None,
                            install_orders: true,
                        });
                    }
                }
            }
        }
        let next = self.mapped(law, &edges)?;
        next.validate(law)?;
        Ok(next)
    }

    /// Push every possible discrete execution configuration through the same
    /// stable-identity bundle compiler used by the retained physical branches.
    /// Submission has zero instantaneous wealth and preserves inventory.
    pub(crate) fn prepared(
        &self,
        model: &Model,
        law: &JointLaw,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        choice: &qvi::Choice,
    ) -> Result<Option<Self>> {
        self.validate(law)?;
        let qvi::Choice::Intervene(id) = choice else {
            return Ok(Some(self.clone()));
        };
        let Some(configurations) = &self.configurations else {
            return Ok(None);
        };
        let binding = law
            .interventions
            .iter()
            .find(|binding| binding.mode == prior.known_mode && binding.action == *id)
            .ok_or("prepared support intervention transport missing")?;
        let action = model.modes[prior.known_mode]
            .interventions
            .iter()
            .find(|action| action.id == *id)
            .ok_or("prepared support intervention missing")?;
        let new_indices = binding
            .destination_commands
            .iter()
            .enumerate()
            .filter_map(|(index, from)| from.is_none().then_some(index))
            .collect::<Vec<_>>();
        if new_indices.is_empty() {
            // Direct economic impulses require a separate omitted reward map.
            return Ok(None);
        }
        let mut images = Vec::new();
        for configuration in configurations {
            let (transport, reset) = commands::common_command_transport(
                model,
                law,
                configuration.mode,
                &configuration.orders,
                &configuration.commands,
                prior,
                binding,
                action,
                &posterior.known_commands,
                &posterior.known_coordinates,
                &new_indices,
            )?;
            let mut image = ExecutionConfiguration {
                mode: reset.mode,
                orders: transport
                    .destination_slots
                    .iter()
                    .map(|from| {
                        from.and_then(|index| configuration.orders.get(index).cloned().flatten())
                    })
                    .collect(),
                commands: configuration.commands.clone(),
            };
            for &index in &new_indices {
                image.commands.push(
                    posterior
                        .known_commands
                        .get(index)
                        .ok_or("prepared canonical command missing")?
                        .clone(),
                );
            }
            image.install_command_orders(law)?;
            if !images.contains(&image) {
                images.push(image);
            }
        }
        let mut next = Self {
            modes: Vec::new(),
            commands: Vec::new(),
            configurations: Some(images),
        };
        for configuration in next.configurations.as_ref().unwrap() {
            insert(&mut next.modes, configuration.mode);
            for (index, binding) in configuration.commands.iter().enumerate() {
                if let Some(command) = next
                    .commands
                    .iter_mut()
                    .find(|command| command.binding.identity == binding.identity)
                {
                    if command.binding != *binding {
                        return Err("prepared identity has inconsistent bindings".into());
                    }
                    insert(&mut command.locations, (configuration.mode, index));
                } else {
                    next.commands.push(IdentitySupport {
                        binding: binding.clone(),
                        locations: vec![(configuration.mode, index)],
                        may_be_absent: false,
                    });
                }
            }
        }
        for command in &mut next.commands {
            command.may_be_absent = next
                .configurations
                .as_ref()
                .unwrap()
                .iter()
                .any(|configuration| !configuration.commands.contains(&command.binding));
        }
        next.validate(law)?;
        Ok(Some(next))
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
                slots: binding.destination_slots.clone(),
                activation: None,
                install_orders: true,
            });
        }
        let next = self.mapped(law, &edges)?;
        next.validate(law)?;
        Ok(next)
    }

    fn mapped(&self, law: &JointLaw, edges: &[Edge]) -> Result<Self> {
        let mut next = Self {
            modes: Vec::new(),
            commands: Vec::new(),
            configurations: self.configurations.as_ref().map(|_| Vec::new()),
        };
        if let (Some(source), Some(destination)) = (&self.configurations, &mut next.configurations)
        {
            for configuration in source {
                for edge in edges
                    .iter()
                    .filter(|edge| edge.source == configuration.mode)
                {
                    let image = configuration.mapped(law, edge)?;
                    if !destination.contains(&image) {
                        if destination.len() >= law.maximum_branches {
                            return Err(qvi::COMPUTE_DEADLINE.into());
                        }
                        destination.push(image);
                    }
                }
            }
        }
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
        Ok(next)
    }

    /// Inductive support, including configurations on omitted FSP paths.
    pub(crate) fn possible_modes(&self) -> &[usize] {
        &self.modes
    }

    pub(crate) fn validate(&self, law: &JointLaw) -> Result<()> {
        if self.modes.windows(2).any(|p| p[0] >= p[1])
            || self.modes.iter().any(|m| *m >= law.catalog.len())
        {
            return Err("invalid command support modes".into());
        }
        if let Some(configurations) = &self.configurations {
            if configurations.is_empty() || configurations.len() > law.maximum_branches {
                return Err("invalid complete execution support size".into());
            }
            let mut seen = std::collections::BTreeSet::new();
            for configuration in configurations {
                let key = serde_json::to_vec(configuration).map_err(|e| e.to_string())?;
                if !seen.insert(key) || !self.modes.contains(&configuration.mode) {
                    return Err("duplicate or uncovered execution configuration".into());
                }
                let mode = law
                    .catalog
                    .get(configuration.mode)
                    .ok_or("execution support catalog mode missing")?;
                if configuration.orders.len() != mode.sides.len()
                    || configuration.commands.len() != mode.commands.len()
                    || configuration
                        .commands
                        .iter()
                        .enumerate()
                        .any(|(index, binding)| {
                            configuration.commands[..index]
                                .iter()
                                .any(|previous| previous.identity == binding.identity)
                                || !self.commands.iter().any(|command| {
                                    command.binding == *binding
                                        && command.locations.contains(&(configuration.mode, index))
                                })
                        })
                {
                    return Err("execution configuration differs from identity support".into());
                }
                for command in self
                    .commands
                    .iter()
                    .filter(|command| !command.may_be_absent)
                {
                    if !configuration.commands.contains(&command.binding) {
                        return Err("execution configuration violates command presence".into());
                    }
                }
            }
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
            if self.configurations.as_ref().is_some_and(|configurations| {
                !configurations.contains(&ExecutionConfiguration::from_cell(cell))
            }) {
                return Err("complete execution support omits a retained configuration".into());
            }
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
            slots: (0..law.catalog[mode].sides.len()).map(Some).collect(),
            activation: None,
            install_orders: false,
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

impl ExecutionConfiguration {
    fn from_cell(cell: &ConditionalCmeState) -> Self {
        Self {
            mode: cell.state.mode,
            orders: cell.order_keys.clone(),
            commands: cell.commands.clone(),
        }
    }

    fn mapped(&self, law: &JointLaw, edge: &Edge) -> Result<Self> {
        let mut source = self.clone();
        if let Some(index) = edge.activation {
            let action = &law.catalog[source.mode].commands[index].action;
            if let Some(slot) = commands::command_slot(law, source.mode, action.order())? {
                use super::super::super::parametric::CatalogCommandAction;
                if matches!(
                    action,
                    CatalogCommandAction::Post { .. }
                        | CatalogCommandAction::Amend { .. }
                        | CatalogCommandAction::Reduce { .. }
                ) {
                    source.orders[slot] = source.commands[index].result.clone();
                }
            }
        }
        let mut image = Self {
            mode: edge.destination,
            orders: edge
                .slots
                .iter()
                .map(|from| from.and_then(|index| source.orders.get(index).cloned().flatten()))
                .collect(),
            commands: edge
                .commands
                .iter()
                .map(|from| {
                    source
                        .commands
                        .get(from.ok_or("support edge creates an unbound command")?)
                        .cloned()
                        .ok_or_else(|| "support edge command index missing".into())
                })
                .collect::<Result<_>>()?,
        };
        if edge.install_orders {
            image.install_command_orders(law)?;
        }
        Ok(image)
    }

    fn install_command_orders(&mut self, law: &JointLaw) -> Result<()> {
        commands::install_command_orders(law, self.mode, &mut self.orders, &self.commands)
    }
}

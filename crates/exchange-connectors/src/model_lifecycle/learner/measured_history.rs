//! Only completed measurements observed in this process survive an in-process
//! model refresh. No external archive or previous run is a calibration source.
use super::*;

impl LearnerState {
    pub(in crate::model_lifecycle) fn measurement_counts(&self) -> [u64; 4] {
        let [post, cancel, amend] = self.execution.commands.inputs();
        [post, cancel, amend, self.execution.tracked_orders]
    }
    pub(in crate::model_lifecycle) fn carry_measurements(&mut self, old: &Self) -> Result<()> {
        self.execution
            .commands
            .restore_measured(old.execution.commands.measured())?;
        self.execution.commands.carry_channel(&old.execution.commands);
        self.execution.closed_durations = old.execution.closed_durations.clone();
        self.execution.tracked_orders = old.execution.tracked_orders;
        Ok(())
    }
}

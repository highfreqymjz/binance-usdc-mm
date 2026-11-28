//! Private stream from the lifecycle Learner to its build subprocess.
use super::*;
use std::io::{BufRead, Write};

const STREAM_FORMAT: &str = "mm-model-build-window-v2";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    stream_format: String,
    window: FitWindow,
    mark_sequences: usize,
}

pub(crate) fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(|e| e.to_string())?;
    writer.write_all(b"\n").map_err(|e| e.to_string())
}

pub(crate) struct Reader<R> {
    reader: R,
    frame: Vec<u8>,
}

type OwnOrders = crate::action_evidence::Dataset;

pub(crate) fn write_own_orders(writer: &mut impl Write, evidence: Option<OwnOrders>) -> Result<()> {
    write_frame(writer, &evidence.is_some())?;
    let Some(mut evidence) = evidence else { return Ok(()) };
    let scopes = evidence.decision_scopes.take();
    let groups = evidence.p2_evidence.as_mut().map(|report| std::mem::take(&mut report.groups));
    let observations = std::mem::take(&mut evidence.observations);
    let settled = std::mem::take(&mut evidence.settled_cycles);
    let unsettled = std::mem::take(&mut evidence.unsettled_pairs);
    let dispatch = std::mem::take(&mut evidence.dispatch);
    write_frame(writer, &(evidence, scopes.as_ref().map(BTreeMap::len), groups.as_ref().map(Vec::len),
        observations.len(), settled.len(), unsettled.len(), dispatch.len()))?;
    for row in scopes.into_iter().flatten() { write_frame(writer, &row)?; }
    for row in groups.into_iter().flatten() { write_frame(writer, &row)?; }
    for row in observations { write_frame(writer, &row)?; }
    for row in settled { write_frame(writer, &row)?; }
    for row in unsettled { write_frame(writer, &row)?; }
    for row in dispatch { write_frame(writer, &row)?; }
    Ok(())
}

impl<R: BufRead> Reader<R> {
    pub(crate) fn read_own_orders(&mut self) -> Result<Option<OwnOrders>> {
        if !self.read_frame::<bool>("own-order evidence presence")? { return Ok(None); }
        let (mut dataset, scopes, groups, observations, settled, unsettled, dispatch):
            (OwnOrders, Option<usize>, Option<usize>, usize, usize, usize, usize) =
            self.read_frame("own-order evidence header")?;
        if let Some(count) = scopes {
            let mut map = BTreeMap::new();
            for _ in 0..count {
                let (key, value) = self.read_frame("decision scope")?;
                if map.insert(key, value).is_some() { return Err("duplicate decision scope".into()); }
            }
            dataset.decision_scopes = Some(map);
        }
        match (dataset.p2_evidence.as_mut(), groups) {
            (Some(report), Some(count)) => {
                for _ in 0..count { report.groups.push(self.read_frame("coverage group")?); }
            }
            (None, None) => (),
            _ => return Err("missing own-order coverage header".into()),
        }
        for _ in 0..observations { dataset.observations.push(self.read_frame("own-order observation")?); }
        for _ in 0..settled { dataset.settled_cycles.push(self.read_frame("settled cycle")?); }
        for _ in 0..unsettled { dataset.unsettled_pairs.push(self.read_frame("unsettled pair")?); }
        for _ in 0..dispatch { dataset.dispatch.push(self.read_frame("own-order dispatch")?); }
        Ok(Some(dataset))
    }
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            frame: Vec::new(),
        }
    }

    pub(crate) fn read_frame<T: serde::de::DeserializeOwned>(&mut self, kind: &str) -> Result<T> {
        self.frame.clear();
        self.reader
            .read_until(b'\n', &mut self.frame)
            .map_err(|e| format!("model build {kind}: {e}"))?;
        if self.frame.last() != Some(&b'\n') {
            return Err(format!("model build {kind}: truncated frame"));
        }
        serde_json::from_slice(&self.frame).map_err(|e| format!("model build {kind}: {e}"))
    }

    pub(crate) fn read_fit_window(mut self) -> Result<FitWindow> {
        // The larger own-order parsing buffer need not stay resident.
        self.frame = Vec::new();
        let header: Header = self.read_frame("window header")?;
        if header.stream_format != STREAM_FORMAT {
            return Err("unknown model build window stream format".into());
        }
        let mut window = header.window;
        for _ in 0..header.mark_sequences {
            let count: usize = self.read_frame("sequence length")?;
            let mut sequence = Vec::new();
            for _ in 0..count {
                sequence.push(self.read_frame("official Mark sample")?);
            }
            window.mark_series.push(sequence);
        }
        if !self.reader.fill_buf().map_err(|e| e.to_string())?.is_empty() {
            return Err("trailing data in model build window stream".into());
        }
        Ok(window)
    }
}

pub(crate) fn write_fit_window(writer: &mut impl Write, mut window: FitWindow) -> Result<()> {
    let mark_series = std::mem::take(&mut window.mark_series);
    write_frame(writer, &Header {
        stream_format: STREAM_FORMAT.into(),
        window,
        mark_sequences: mark_series.len(),
    })?;
    for sequence in mark_series {
        write_frame(writer, &sequence.len())?;
        for sample in sequence {
            write_frame(writer, &sample)?;
        }
    }
    Ok(())
}

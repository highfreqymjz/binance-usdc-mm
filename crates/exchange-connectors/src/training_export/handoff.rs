//! Private model-build stream. The offline Dataset JSON and its evidence
//! identity are independent of this transport.
use super::*;
use std::{
    collections::HashMap,
    io::{BufRead, Write},
};

const STREAM_FORMAT: &str = "mm-model-build-window-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    stream_format: String,
    format: String,
    source_kind: String,
    symbol: String,
    inputs: Vec<Input>,
    spec_sha256: String,
    spec: Spec,
    signatures: BTreeMap<String, u64>,
    breaks: BTreeMap<String, u64>,
    replayed: u64,
    refused: BTreeMap<String, u64>,
    caveats: Vec<String>,
    receipts: usize,
    sequences: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SequenceHeader {
    prior_time: f64,
    initial_snapshot: InitialSnapshot,
    initial_receipt: usize,
    initial: InformationState,
    start: f64,
    observation: Vec<FeatureObservation>,
    initial_features: Vec<Option<f64>>,
    records: usize,
}

/// Each observation is transmitted with its annotation and an index into
/// the already transmitted audit. No intermediate received-record vector.
#[derive(Deserialize)]
struct Record(
    usize,
    f64,
    String,
    Option<String>,
    Vec<Option<f64>>,
    Annotation,
);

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

    pub(crate) fn read_dataset(mut self) -> Result<Dataset> {
        // The job header may carry own-order evidence. Its larger parsing
        // buffer need not stay resident while the public window is decoded.
        self.frame = Vec::new();
        let header: Header = self.read_frame("dataset header")?;
        if header.stream_format != STREAM_FORMAT || header.format != FORMAT {
            return Err("unknown model build training stream format".into());
        }

        let mut audit = Vec::new();
        for _ in 0..header.receipts {
            audit.push(self.read_frame::<Arc<ReceiptEvidence>>("receipt")?);
        }
        let receipt = |index: usize| -> Result<Arc<ReceiptEvidence>> {
            audit
                .get(index)
                .cloned()
                .ok_or_else(|| "model build record names a receipt outside the audit".into())
        };
        let mut sequences = Vec::new();
        let mut annotations = Vec::new();
        for _ in 0..header.sequences {
            let sequence: SequenceHeader = self.read_frame("sequence header")?;
            let initial_receipt = receipt(sequence.initial_receipt)?;
            let mut received = Vec::new();
            let mut notes = Vec::new();
            for _ in 0..sequence.records {
                let Record(index, end, flow, label, features, note) = self.read_frame("record")?;
                received.push(Received {
                    receipt: receipt(index)?,
                    end,
                    flow,
                    label,
                    features,
                });
                notes.push(note);
            }
            sequences.push(Sequence {
                prior_time: sequence.prior_time,
                initial_snapshot: sequence.initial_snapshot,
                initial_receipt,
                initial: sequence.initial,
                start: sequence.start,
                received: Arc::new(received),
                observation: sequence.observation,
                initial_features: sequence.initial_features,
            });
            annotations.push(Arc::new(notes));
        }
        if !self
            .reader
            .fill_buf()
            .map_err(|e| e.to_string())?
            .is_empty()
        {
            return Err("trailing data in model build training stream".into());
        }

        Ok(Dataset {
            format: header.format,
            receipt_audit: audit,
            wire_payloads: BTreeMap::new(),
            source_kind: header.source_kind,
            symbol: header.symbol,
            inputs: header.inputs,
            spec_sha256: header.spec_sha256,
            spec: header.spec,
            sequences,
            annotations,
            signatures: header.signatures,
            breaks: header.breaks,
            replayed: header.replayed,
            refused: header.refused,
            caveats: header.caveats,
        })
    }
}

/// The assembler's windows share audit receipts with their sequences.
pub(crate) fn write_dataset(writer: &mut impl Write, dataset: Dataset) -> Result<()> {
    let Dataset {
        format,
        receipt_audit,
        wire_payloads,
        source_kind,
        symbol,
        inputs,
        spec_sha256,
        spec,
        sequences,
        annotations,
        signatures,
        breaks,
        replayed,
        refused,
        caveats,
    } = dataset;
    if !wire_payloads.is_empty() {
        return Err("model build window must be identified before omitting raw payloads".into());
    }
    if sequences.len() != annotations.len() {
        return Err("model build annotation/sequence dimensions differ".into());
    }

    fn identity(receipt: &ReceiptEvidence) -> (&str, &str, u64, u64) {
        (
            &receipt.run_id,
            &receipt.source,
            receipt.epoch,
            receipt.sequence,
        )
    }
    let receipt_positions: HashMap<_, _> = receipt_audit
        .iter()
        .enumerate()
        .map(|(i, receipt)| (identity(receipt), i))
        .collect();
    if receipt_positions.len() != receipt_audit.len() {
        return Err("duplicate model build receipt identity".into());
    }
    let position = |receipt: &Arc<ReceiptEvidence>| {
        let index = *receipt_positions
            .get(&identity(receipt))
            .ok_or("model build sequence receipt absent from audit")?;
        let audited = &receipt_audit[index];
        if !Arc::ptr_eq(receipt, audited) && receipt != audited {
            return Err("model build sequence/audit evidence mismatch");
        }
        Ok(index)
    };
    write_frame(
        writer,
        &Header {
            stream_format: STREAM_FORMAT.into(),
            format,
            source_kind,
            symbol,
            inputs,
            spec_sha256,
            spec,
            signatures,
            breaks,
            replayed,
            refused,
            caveats,
            receipts: receipt_audit.len(),
            sequences: sequences.len(),
        },
    )?;
    for receipt in &receipt_audit {
        write_frame(writer, receipt)?;
    }
    for (sequence, notes) in sequences.into_iter().zip(annotations) {
        if sequence.received.len() != notes.len() {
            return Err("model build annotation/record dimensions differ".into());
        }
        write_frame(
            writer,
            &SequenceHeader {
                prior_time: sequence.prior_time,
                initial_snapshot: sequence.initial_snapshot,
                initial_receipt: position(&sequence.initial_receipt)?,
                initial: sequence.initial,
                start: sequence.start,
                observation: sequence.observation,
                initial_features: sequence.initial_features,
                records: sequence.received.len(),
            },
        )?;
        for (record, note) in sequence.received.iter().zip(notes.iter()) {
            write_frame(
                writer,
                &(
                    position(&record.receipt)?,
                    record.end,
                    &record.flow,
                    &record.label,
                    &record.features,
                    note,
                ),
            )?;
        }
    }
    Ok(())
}

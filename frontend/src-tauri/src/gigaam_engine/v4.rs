use anyhow::{ensure, Result};
use ndarray::{s, Array1, Array3};
use ort::session::Session;
use ort::value::TensorRef;
use sentencepiece_rs::SentencePieceProcessor;
use std::path::Path;

use super::features::{FeatureExtractor, N_MELS, SAMPLE_RATE};
use super::model::open_session;
use crate::onnx_threads::Role;

pub(super) const ENCODER: &str = "v4_rnnt_encoder.int8.onnx";
pub(super) const ADVANCE: &str = "v4_rnnt_advance.onnx";
pub(super) const TOKENIZER: &str = "v4_rnnt_e2e_tokenizer.model";

pub(super) struct GigaamV4Model {
    encoder: Session,
    advance: Session,
    features: FeatureExtractor,
    tokenizer: SentencePieceProcessor,
}

impl GigaamV4Model {
    pub(super) fn new(dir: &Path) -> Result<Self> {
        Ok(Self {
            encoder: open_session(&dir.join(ENCODER), Role::GigaamEncoder)?,
            advance: open_session(&dir.join(ADVANCE), Role::GigaamStep)?,
            features: FeatureExtractor::v4(),
            tokenizer: SentencePieceProcessor::open(dir.join(TOKENIZER))?,
        })
    }

    /// Full-context inference for a single 16 kHz utterance. The batch
    /// pipeline already splits long speech at silences before passing it here.
    pub(super) fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        ensure!(
            samples.len() <= 30 * SAMPLE_RATE as usize,
            "GigaAM v4 expects at most 30 seconds of audio per segment"
        );
        let (features, frames) = self.features.compute(samples);
        if frames < 16 {
            return Ok(String::new());
        }
        let features = Array3::from_shape_vec((1, N_MELS, frames), features)?;
        let lengths = Array1::from_vec(vec![frames as i64]);
        let encoded = self.encoder.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view(features.view())?,
            "length" => TensorRef::from_array_view(lengths.view())?,
        ])?;
        let decoded = self.advance.run(ort::inputs![
            "projected" => &encoded["head_outputs"],
            "lengths" => &encoded["encoded_len"],
        ])?;
        // The fused decoder returns [emission, head, batch] token IDs, with
        // -1 for padding. Head 0 carries formatted text. No frame indices
        // are exported by this graph.
        let tokens = decoded["tokens"]
            .try_extract_array::<i64>()?
            .into_dimensionality::<ndarray::Ix3>()?;
        ensure!(
            tokens.shape()[1..] == [2, 1],
            "Invalid GigaAM v4 decoder output"
        );
        let ids: Vec<usize> = tokens
            .slice(s![.., 0, 0])
            .iter()
            .filter_map(|&id| usize::try_from(id).ok())
            .collect();
        Ok(self.tokenizer.decode_ids(&ids)?)
    }
}

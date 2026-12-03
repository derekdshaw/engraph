/// Tokens; messages above this get compressed during ingest.
pub const COMPRESS_THRESHOLD_TOKENS: u32 = 2_000;

pub(crate) fn sha256(bytes: &[u8]) -> Vec<u8> {
    engraph_core::utils::sha256(bytes).to_vec()
}

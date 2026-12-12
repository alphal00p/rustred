//! Raw Symbolica byte streams (mode A).
//!
//! - `state`: `State::export` / `State::export_partial` alone;
//! - `export`: `Atom::export`: a partial state, u64 term count, that many
//!   atom records (`Atom::import` sums several terms);
//! - `state-records`: a state followed by atom records (`AtomView::write`)
//!   until the end, as hosts that store a state with several expressions do;
//! - `records`: atom records without a state (also a bincode `Atom`); the
//!   rational polynomials in them are then checked for framing only.

use crate::atom::{Context, Stats};
use crate::error::{Error, Result};
use crate::state::{self, STATE_MAGIC};

/// The layout of a raw stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobKind {
    State,
    Export,
    StateRecords,
    Records,
}

impl BlobKind {
    pub fn name(self) -> &'static str {
        match self {
            BlobKind::State => "state",
            BlobKind::Export => "export",
            BlobKind::StateRecords => "state-records",
            BlobKind::Records => "records",
        }
    }

    pub fn parse(s: &str) -> Option<Option<BlobKind>> {
        Some(match s {
            "auto" => None,
            "state" => Some(BlobKind::State),
            "export" => Some(BlobKind::Export),
            "state-records" => Some(BlobKind::StateRecords),
            "records" => Some(BlobKind::Records),
            _ => return None,
        })
    }
}

fn records(src: &[u8], base: usize, ctx: &Context, out: &mut Vec<u8>, stats: &mut Stats) -> Result<usize> {
    let mut at = 0;
    let mut n = 0;
    while at < src.len() {
        at += state::transcode_record(&src[at..], ctx, out, stats)
            .map_err(|e| e.in_file(format!("atom record at byte {}", base + at)))?;
        n += 1;
    }
    Ok(n)
}

fn convert_as(src: &[u8], kind: BlobKind, stats: &mut Stats) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len());
    match kind {
        BlobKind::Records => {
            if src.is_empty() {
                return Err(Error::Truncated {
                    what: "atom record",
                    offset: 0,
                });
            }
            records(src, 0, &Context::default(), &mut out, stats)?;
        }
        BlobKind::State => {
            state::transcode_state_section(src, &mut out, stats)?;
        }
        BlobKind::StateRecords => {
            let (used, summary) = state::transcode_state(src, &mut out, stats)?;
            records(&src[used..], used, &state::context(&summary), &mut out, stats)?;
        }
        BlobKind::Export => {
            let (used, summary) = state::transcode_state(src, &mut out, stats)?;
            let n = src.get(used..used + 8).ok_or(Error::Truncated {
                what: "export term count",
                offset: used,
            })?;
            out.extend_from_slice(n);
            let n = u64::from_le_bytes(n.try_into().unwrap());
            let ctx = state::context(&summary);
            let mut at = used + 8;
            for _ in 0..n {
                if at >= src.len() {
                    return Err(Error::Truncated {
                        what: "export atom record",
                        offset: at,
                    });
                }
                at += state::transcode_record(&src[at..], &ctx, &mut out, stats)
                    .map_err(|e| e.in_file(format!("atom record at byte {at}")))?;
            }
            if at != src.len() {
                return Err(Error::TrailingBytes {
                    what: "exported expression",
                    count: src.len() - at,
                });
            }
        }
    }
    Ok(out)
}

/// Convert a raw stream; `kind = None` detects it: a stream with the state
/// magic is `export` when its remainder is exactly a term count and that many
/// records, else `state` when nothing follows the state, else
/// `state-records`; a stream without the magic is `records`.
pub fn convert_blob(src: &[u8], kind: Option<BlobKind>) -> Result<(Vec<u8>, BlobKind, Stats)> {
    let candidates: &[BlobKind] = match kind {
        Some(k) => &[k][..],
        None if src.len() >= 4 && u32::from_le_bytes(src[..4].try_into().unwrap()) == STATE_MAGIC => {
            &[BlobKind::Export, BlobKind::State, BlobKind::StateRecords]
        }
        None => &[BlobKind::Records],
    };
    let mut first_error = None;
    for &k in candidates {
        let mut stats = Stats::default();
        match convert_as(src, k, &mut stats) {
            Ok(out) => return Ok((out, k, stats)),
            Err(e) => {
                // Version and format refusals do not depend on the layout.
                if matches!(e, Error::UnsupportedStateVersion { .. } | Error::BadMagic { .. }) {
                    return Err(e);
                }
                first_error.get_or_insert(e);
            }
        }
    }
    Err(first_error.unwrap())
}

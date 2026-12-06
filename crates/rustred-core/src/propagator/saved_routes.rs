//! Saved verified route maps of a p library (p artefact v2,
//! notes/artifact-ordering.SPEC.md item 4; owner: M5 m5-1l3l).
//!
//! Every Route key of a routed sector is transported onto its owner through a
//! verified momentum map (`engine::compile_route`: `symmetry::verify`, then
//! `integral_transport::compile`). The verification is exact algebra and
//! was a quarter of a cold 1L-3L request (M5 1L-3L profile). A package can
//! carry the verifications once, recorded when it is written
//! ([`export_saved_routes`], file `routes.rrbin`): the engine then restores
//! the map of a sector on its first use (`SavedVerifiedMap::restore`, a
//! trusted restore that checks shapes and table membership, not the algebra)
//! and compiles the same transport. A sector without a record, or a record
//! that does not restore, is verified as before, so a missing or partial file
//! changes nothing but time. The records are bound to the library by
//! [`P_SAVED_ROUTES_SCHEMA`] and `SAVED_VERIFIED_MAP_SEMANTICS` (a mismatch is
//! refused at load: [`PError::VersionMismatch`]) and by the package files
//! (`SHA256SUMS`, vakint's listed-file check). Loading with `verify_descent`
//! ignores them (`load_p_library`).

use crate::sector::symmetry::VerifiedMap;
use crate::sector::symmetry::saved::{
    SAVED_VERIFIED_MAP_SEMANTICS, SavedValueTable, SavedValueTableBuilder, SavedVerifiedMap,
};

use super::PresentationId;
use super::census::SignedAffineLoopMap;
use super::engine::{routed_sectors, verify_route};
use super::error::PError;
use super::library::PLibrary;
use super::presentation::Presentation;

/// Schema of `routes.rrbin`; bump it when its record layout changes.
pub const P_SAVED_ROUTES_SCHEMA: &str = "rustred.p-saved-routes.v2";

#[derive(bincode::Encode, bincode::Decode)]
struct RoutesFile {
    schema: String,
    semantics: String,
    entries: Vec<RouteEntry>,
}

#[derive(bincode::Encode, bincode::Decode)]
struct RouteEntry {
    presentation: u32,
    support: u64,
    /// What the record was verified for: the owner's presentation and
    /// support and the census map. A record is restored only for exactly
    /// these (a package whose census routes the sector otherwise verifies it).
    target: u32,
    target_support: u64,
    map: SavedLoopMap,
    /// `RouteBlob`, decoded on the sector's first use.
    blob: Vec<u8>,
}

/// memlow2: a [`RouteEntry`] read in place: the same bytes, the blob borrowed
/// from the file.
#[derive(bincode::BorrowDecode)]
struct RouteEntryRef<'a> {
    presentation: u32,
    support: u64,
    target: u32,
    target_support: u64,
    map: SavedLoopMap,
    blob: &'a [u8],
}

#[derive(Clone, PartialEq, Eq, bincode::Encode, bincode::Decode)]
struct SavedLoopMap {
    loops_in: u8,
    loops_out: u8,
    loop_linear: Vec<i64>,
    loop_external: Vec<i64>,
    external_sign: i8,
}

impl SavedLoopMap {
    fn of(map: &SignedAffineLoopMap) -> Self {
        Self {
            loops_in: map.loops_in,
            loops_out: map.loops_out,
            loop_linear: map.loop_linear.to_vec(),
            loop_external: map.loop_external.to_vec(),
            external_sign: map.external_sign,
        }
    }
}

#[derive(bincode::Encode, bincode::Decode)]
struct RouteBlob {
    table: SavedValueTable,
    map: SavedVerifiedMap,
}

/// The saved route verifications of a library, by routed sector.
///
/// memlow2: the records stay in the bytes of `routes.rrbin` (mapped read-only
/// from a package directory, so that the jobs of a node share the page cache
/// and a process holds only the pages it reads; an embedded package's bytes
/// are borrowed); one scan at load indexes each record's offset by sector,
/// and [`Self::restore`] decodes the one record it needs. Nothing is
/// written: a read-only structure, safe under the worker threads.
#[derive(Default)]
pub struct PSavedRoutes {
    bytes: RouteBytes,
    /// `(presentation, support, offset of its record)`, by sector.
    index: Box<[(PresentationId, u64, u64)]>,
}

impl std::fmt::Debug for PSavedRoutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PSavedRoutes({} sectors)", self.index.len())
    }
}

/// The bytes of a `routes.rrbin`.
enum RouteBytes {
    Owned(Box<[u8]>),
    Static(&'static [u8]),
    #[cfg(unix)]
    Mapped(Mapped),
}

impl Default for RouteBytes {
    fn default() -> Self {
        Self::Static(&[])
    }
}

impl RouteBytes {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Static(bytes) => bytes,
            #[cfg(unix)]
            Self::Mapped(mapped) => mapped.bytes(),
        }
    }
}

/// A file mapped read-only and private (`mmap`); unmapped on drop. The
/// package writer (`write_routes` of rustred-app) never rewrites routes.rrbin
/// in place: it replaces the file by a rename, so a mapping keeps the old
/// file's bytes. Rewriting the file in place by other means while a library
/// is loaded from it can SIGBUS the process or show it mixed bytes.
#[cfg(unix)]
struct Mapped {
    pointer: *const u8,
    len: usize,
}

// The mapping is read-only for its whole life.
#[cfg(unix)]
unsafe impl Send for Mapped {}
#[cfg(unix)]
unsafe impl Sync for Mapped {}

/// `MAP_POPULATE` where the platform has it (Linux).
#[cfg(target_os = "linux")]
const POPULATE: libc::c_int = libc::MAP_POPULATE;
#[cfg(all(unix, not(target_os = "linux")))]
const POPULATE: libc::c_int = 0;

#[cfg(unix)]
impl Mapped {
    fn open(path: &std::path::Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| std::io::Error::other("file too large to map"))?;
        if len == 0 {
            return Ok(Self {
                pointer: std::ptr::NonNull::<u8>::dangling().as_ptr(),
                len: 0,
            });
        }
        // SAFETY: a fresh private read-only mapping of an open file; the
        // pointer is checked, and the mapping lives until `Drop`. The pages
        // are read in at once (MAP_POPULATE: one sequential read instead of a
        // fault per page during the index scan, which reads them all; pages
        // a node's other jobs already read are only mapped).
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | POPULATE,
                file.as_raw_fd(),
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            pointer: pointer.cast::<u8>().cast_const(),
            len,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `len` readable bytes from `pointer` while `self` lives.
        unsafe { std::slice::from_raw_parts(self.pointer, self.len) }
    }
}

#[cfg(unix)]
impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: the mapping made in `open`, unmapped once.
            unsafe {
                libc::munmap(self.pointer.cast_mut().cast(), self.len);
            }
        }
    }
}

fn malformed(detail: impl std::fmt::Display) -> PError {
    PError::MalformedLibrary(format!("saved routes: {detail}"))
}

impl PSavedRoutes {
    /// Read `routes.rrbin` (copied): its schema and the verified-map
    /// semantics first.
    pub fn decode(bytes: &[u8]) -> Result<Self, PError> {
        Self::index(RouteBytes::Owned(bytes.into()))
    }

    /// memlow2: [`Self::decode`] of an embedded package's bytes (borrowed).
    pub fn decode_static(bytes: &'static [u8]) -> Result<Self, PError> {
        Self::index(RouteBytes::Static(bytes))
    }

    /// memlow2: [`Self::decode`] of the file at `path`, mapped read-only
    /// (read on a platform without `mmap`).
    pub fn map_file(path: &std::path::Path) -> std::io::Result<Result<Self, PError>> {
        #[cfg(unix)]
        let bytes = RouteBytes::Mapped(Mapped::open(path)?);
        #[cfg(not(unix))]
        let bytes = RouteBytes::Owned(std::fs::read(path)?.into_boxed_slice());
        Ok(Self::index(bytes))
    }

    /// The records' offsets by sector: one scan of the bytes, nothing copied.
    fn index(bytes: RouteBytes) -> Result<Self, PError> {
        let config = bincode::config::standard();
        let all = bytes.bytes();
        let mut at = 0_usize;
        let rest = |at: usize| all.get(at..).ok_or_else(|| malformed("truncated"));
        let (schema, used): (String, usize) =
            bincode::decode_from_slice(rest(at)?, config).map_err(malformed)?;
        at += used;
        let (semantics, used): (String, usize) =
            bincode::decode_from_slice(rest(at)?, config).map_err(malformed)?;
        at += used;
        for (name, found, expected) in [
            ("P_SAVED_ROUTES_SCHEMA", &schema, P_SAVED_ROUTES_SCHEMA),
            (
                "SAVED_VERIFIED_MAP_SEMANTICS",
                &semantics,
                SAVED_VERIFIED_MAP_SEMANTICS,
            ),
        ] {
            if found != expected {
                return Err(PError::VersionMismatch {
                    name: name.to_owned(),
                    found: found.clone(),
                    expected: expected.to_owned(),
                });
            }
        }
        // The entries' count, as `Vec<RouteEntry>` encodes it.
        let (count, used): (u64, usize) =
            bincode::decode_from_slice(rest(at)?, config).map_err(malformed)?;
        at += used;
        let mut index = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(all.len()));
        for _ in 0..count {
            let (entry, used): (RouteEntryRef<'_>, usize) =
                bincode::borrow_decode_from_slice(rest(at)?, config).map_err(malformed)?;
            index.push((PresentationId(entry.presentation), entry.support, at as u64));
            at += used;
        }
        if at != all.len() {
            return Err(malformed("trailing bytes"));
        }
        // The file holds them in census order; any order is accepted.
        if !index.is_sorted_by(|a, b| (a.0, a.1) < (b.0, b.1)) {
            index.sort_unstable_by_key(|&(presentation, support, _)| (presentation, support));
            if let Some(pair) = index
                .windows(2)
                .find(|pair| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1))
            {
                return Err(malformed(format!(
                    "sector {:#x} of presentation {} twice",
                    pair[0].1, pair[0].0.0
                )));
            }
        }
        Ok(Self {
            bytes,
            index: index.into_boxed_slice(),
        })
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The saved map of sector `support` of `source` onto sector
    /// `target_support` of `target` through `map`, restored; `None` without a
    /// record for exactly these, or when it does not restore.
    pub(crate) fn restore(
        &self,
        source: &Presentation,
        target: &Presentation,
        support: u64,
        target_support: u64,
        map: &SignedAffineLoopMap,
    ) -> Option<VerifiedMap> {
        let config = bincode::config::standard();
        let at = self
            .index
            .binary_search_by(|&(presentation, sector, _)| {
                (presentation, sector).cmp(&(source.id, support))
            })
            .ok()?;
        let offset = usize::try_from(self.index[at].2).ok()?;
        let (route, _): (RouteEntryRef<'_>, usize) =
            bincode::borrow_decode_from_slice(self.bytes.bytes().get(offset..)?, config).ok()?;
        // memint1 (batch 5, ML2-1): the record found by the index must be
        // the record OF this sector (a damaged or crafted file could index
        // another sector's record here).
        if (PresentationId(route.presentation), route.support) != (source.id, support)
            || (PresentationId(route.target), route.target_support) != (target.id, target_support)
            || route.map != SavedLoopMap::of(map)
        {
            return None;
        }
        let (blob, _): (RouteBlob, usize) = bincode::decode_from_slice(route.blob, config).ok()?;
        let values = blob
            .table
            .materialize(source.family.coefficient_context())
            .ok()?;
        blob.map
            .restore(&source.family, &target.family, &values)
            .ok()
    }
}

/// Verify the route of every routed sector of `library` and record it:
/// `(routes.rrbin bytes, sectors saved, sectors left to run-time
/// verification because their map has a non-constant coefficient)`.
pub fn export_saved_routes(library: &PLibrary) -> Result<(Vec<u8>, usize, usize), PError> {
    use rayon::prelude::*;
    // Independent exact verifications: on the caller's rayon pool, in census
    // order (the file does not depend on the thread count).
    let records: Vec<Result<Option<RouteEntry>, PError>> = routed_sectors(library)
        .into_par_iter()
        .map(|(presentation, support, target_id, target_support, map)| {
            let source = library.presentation(presentation);
            let target = library.presentation(target_id);
            let verified = verify_route(source, target, map, support)?;
            let mut table = SavedValueTableBuilder::new();
            let Ok(saved) = SavedVerifiedMap::capture(&verified, &mut table) else {
                return Ok(None);
            };
            let blob = RouteBlob {
                table: table.finish(),
                map: saved,
            };
            Ok(Some(RouteEntry {
                presentation: presentation.0,
                support,
                target: target_id.0,
                target_support,
                map: SavedLoopMap::of(map),
                blob: bincode::encode_to_vec(&blob, bincode::config::standard())
                    .map_err(malformed)?,
            }))
        })
        .collect();
    let mut entries = Vec::with_capacity(records.len());
    let mut skipped = 0;
    for record in records {
        match record? {
            Some(entry) => entries.push(entry),
            None => skipped += 1,
        }
    }
    let saved = entries.len();
    let file = RoutesFile {
        schema: P_SAVED_ROUTES_SCHEMA.to_owned(),
        semantics: SAVED_VERIFIED_MAP_SEMANTICS.to_owned(),
        entries,
    };
    let bytes = bincode::encode_to_vec(&file, bincode::config::standard()).map_err(malformed)?;
    Ok((bytes, saved, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// memlow2: the records read in place restore as the decoded ones, from
    /// copied bytes, a mapped file and borrowed bytes; a record restores only
    /// for its own target; truncated or trailing bytes are refused.
    #[test]
    fn saved_routes_restore_in_place_from_bytes_a_mapped_file_and_borrowed_bytes() {
        let library = crate::propagator::testing::boxed_kite_library().unwrap();
        let (bytes, saved, _) = export_saved_routes(&library).unwrap();
        assert!(saved > 0, "the test library saves routes");
        let path = std::env::temp_dir().join(format!(
            "rustred-saved-routes-test-{}-{:?}.rrbin",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, &bytes).unwrap();
        let decoded = PSavedRoutes::decode(&bytes).unwrap();
        let mapped = PSavedRoutes::map_file(&path).unwrap().unwrap();
        let leaked: &'static [u8] = Box::leak(bytes.clone().into_boxed_slice());
        let borrowed = PSavedRoutes::decode_static(leaked).unwrap();
        let all = [&decoded, &mapped, &borrowed];
        for routes in all {
            assert_eq!(routes.len(), saved);
        }
        let mut restored = 0;
        for (presentation, support, target, target_support, map) in routed_sectors(&library) {
            let source = library.presentation(presentation);
            let owner = library.presentation(target);
            let found: Vec<bool> = all
                .iter()
                .map(|routes| {
                    routes
                        .restore(source, owner, support, target_support, map)
                        .is_some()
                })
                .collect();
            assert!(found.iter().all(|&each| each == found[0]));
            restored += usize::from(found[0]);
            assert!(
                decoded
                    .restore(source, owner, support, target_support ^ 1, map)
                    .is_none()
            );
        }
        assert_eq!(restored, saved, "every saved record restores");
        drop(mapped);
        let _ = std::fs::remove_file(&path);
        assert!(PSavedRoutes::decode(&bytes[..bytes.len() - 1]).is_err());
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(PSavedRoutes::decode(&longer).is_err());
    }
}

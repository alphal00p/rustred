//! Files of values at points: text, one line per point with a checksum, so that
//! a file of an interrupted job is read up to its last complete line.
//!
//! The first line names the schema, the plan and the number of values. Every
//! further line is `<prime> <point> <values ...> #<checksum>`, with `failed` in
//! place of the values at a point that cannot be used.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::algebra::reconstruct::ProbeLog;

use super::super::SolverError;

const SCHEMA: &str = "rustred.tangent-sweep-points.v1";

/// A point and its values (`None` for a failed point).
pub(super) type ProbeRecord = (u64, Option<Vec<u64>>);

/// Points per prime.
pub(super) type PointMap = BTreeMap<u64, BTreeMap<u64, Option<Vec<u64>>>>;

#[derive(Serialize, Deserialize, PartialEq)]
struct Header {
    schema: String,
    plan: String,
    outputs: usize,
}

fn invalid(path: &Path, message: impl std::fmt::Display) -> SolverError {
    SolverError::InvalidInput(format!("{}: {message}", path.display()))
}

fn checksum(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..16].to_string()
}

/// The points of a file. A torn last line is left out; any other damage, and a
/// file of another plan, is an error.
pub(super) fn read_points(
    path: &Path,
    plan: &str,
    outputs: usize,
) -> Result<PointMap, SolverError> {
    let text = std::fs::read_to_string(path).map_err(|error| invalid(path, error))?;
    let mut map = PointMap::new();
    let complete = match text.rfind('\n') {
        Some(end) => &text[..=end],
        // Not even a complete header.
        None => return Ok(map),
    };
    let mut lines = complete.lines().enumerate();
    let Some((_, first)) = lines.next() else {
        return Ok(map);
    };
    let header: Header =
        serde_json::from_str(first).map_err(|error| invalid(path, format!("header: {error}")))?;
    if header.schema != SCHEMA || header.plan != plan || header.outputs != outputs {
        return Err(invalid(path, "the points are of another plan"));
    }
    for (number, line) in lines {
        let bad = || invalid(path, format!("line {} is damaged", number + 1));
        let (body, sum) = line.rsplit_once(" #").ok_or_else(bad)?;
        if sum != checksum(body) {
            return Err(bad());
        }
        let mut words = body.split(' ');
        let mut next = || -> Option<u64> { words.next()?.parse().ok() };
        let (prime, x) = (next().ok_or_else(bad)?, next().ok_or_else(bad)?);
        let rest: Vec<&str> = words.collect();
        let values = if rest == ["failed"] {
            None
        } else {
            let values: Vec<u64> = rest
                .iter()
                .map(|word| word.parse().ok().filter(|&value: &u64| value < prime))
                .collect::<Option<_>>()
                .ok_or_else(bad)?;
            if values.len() != outputs {
                return Err(bad());
            }
            Some(values)
        };
        insert(&mut map, prime, x, values)
            .map_err(|message| invalid(path, format!("line {}: {message}", number + 1)))?;
    }
    Ok(map)
}

fn insert(map: &mut PointMap, prime: u64, x: u64, values: Option<Vec<u64>>) -> Result<(), String> {
    let points = map.entry(prime).or_default();
    match points.get(&x) {
        Some(known) if *known != values => Err(format!(
            "the point {x} of the prime {prime} has two different results"
        )),
        _ => {
            points.insert(x, values);
            Ok(())
        }
    }
}

/// The points of a run, in memory, with a file for the new ones.
pub(super) struct PointStore {
    plan: String,
    outputs: usize,
    map: PointMap,
    file: Option<PathBuf>,
}

impl PointStore {
    /// New points are appended to `file`.
    pub(super) fn new(plan: &str, outputs: usize, file: Option<PathBuf>) -> Self {
        Self {
            plan: plan.into(),
            outputs,
            map: PointMap::new(),
            file,
        }
    }

    pub(super) fn merge(&mut self, other: PointMap) -> Result<(), SolverError> {
        for (prime, points) in other {
            for (x, values) in points {
                insert(&mut self.map, prime, x, values).map_err(SolverError::InvalidInput)?;
            }
        }
        Ok(())
    }

    pub(super) fn has(&self, prime: u64, x: u64) -> bool {
        self.map
            .get(&prime)
            .is_some_and(|points| points.contains_key(&x))
    }

    /// Points of all primes.
    pub(super) fn len(&self) -> usize {
        self.map.values().map(BTreeMap::len).sum()
    }

    /// Points of one prime.
    pub(super) fn at_prime(&self, prime: u64) -> usize {
        self.map.get(&prime).map_or(0, BTreeMap::len)
    }

    /// Append records to the file: the header when it is new, and after a torn
    /// line a new one.
    fn append(&self, path: &Path, prime: u64, records: &[ProbeRecord]) -> std::io::Result<()> {
        let mut text = String::new();
        let old = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let complete = old
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        if complete == 0 {
            let header = Header {
                schema: SCHEMA.into(),
                plan: self.plan.clone(),
                outputs: self.outputs,
            };
            text += &serde_json::to_string(&header).map_err(std::io::Error::other)?;
            text.push('\n');
        }
        for (x, values) in records {
            let mut line = format!("{prime} {x}");
            match values {
                None => line.push_str(" failed"),
                Some(values) => {
                    for value in values {
                        let _ = write!(line, " {value}");
                    }
                }
            }
            let sum = checksum(&line);
            text += &format!("{line} #{sum}\n");
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        file.set_len(complete as u64)?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0))?;
        file.write_all(text.as_bytes())?;
        file.sync_data()
    }
}

impl ProbeLog for PointStore {
    fn load(&mut self, prime: u64) -> std::io::Result<Vec<ProbeRecord>> {
        Ok(self
            .map
            .get(&prime)
            .map(|points| {
                points
                    .iter()
                    .map(|(&x, values)| (x, values.clone()))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Without a file, the points are neither kept nor written.
    fn record(&mut self, prime: u64, probes: &[ProbeRecord]) -> std::io::Result<()> {
        let Some(path) = self.file.clone() else {
            return Ok(());
        };
        self.append(&path, prime, probes)?;
        for (x, values) in probes {
            insert(&mut self.map, prime, *x, values.clone()).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_files_resume_and_refuse() {
        let path = std::env::temp_dir().join(format!("tangent-points-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut store = PointStore::new("plan", 2, Some(path.clone()));
        store
            .record(101, &[(5, Some(vec![7, 8])), (6, None)])
            .unwrap();
        store.record(103, &[(5, Some(vec![1, 2]))]).unwrap();
        let read = read_points(&path, "plan", 2).unwrap();
        assert_eq!(read[&101][&5], Some(vec![7, 8]));
        assert_eq!(read[&101][&6], None);
        assert_eq!(read[&103].len(), 1);
        // A torn line is left out, and cut before the next record.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("103 9 1");
        std::fs::write(&path, &text).unwrap();
        assert_eq!(read_points(&path, "plan", 2).unwrap(), read);
        store.record(103, &[(9, Some(vec![3, 4]))]).unwrap();
        let more = read_points(&path, "plan", 2).unwrap();
        assert_eq!(more[&103][&9], Some(vec![3, 4]));
        // Other plans, other counts, changed lines, contradictions.
        assert!(read_points(&path, "other", 2).is_err());
        assert!(read_points(&path, "plan", 3).is_err());
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(" 7 8 ", " 7 9 ")).unwrap();
        assert!(read_points(&path, "plan", 2).is_err());
        let mut other = PointMap::new();
        other.entry(101).or_default().insert(5, Some(vec![7, 9]));
        assert!(store.merge(other).is_err());
        assert!(store.has(101, 6) && !store.has(101, 7));
        assert_eq!((store.len(), store.at_prime(103)), (4, 2));
        std::fs::remove_file(&path).unwrap();
    }
}

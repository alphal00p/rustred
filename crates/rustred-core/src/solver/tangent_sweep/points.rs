//! Files of values at points: text, one line per point with a checksum, so that
//! a file of an interrupted job is read up to its last complete line.
//!
//! The first line names the schema, the plan and the number of values. Every
//! further line is `<prime> <point> <values ...> #<checksum>`, with `certified`
//! after the values of a certified sweep, and with `failed` in place of the values
//! at a point that cannot be used. Version 1 of the schema has no marks: its
//! values count as not certified. A file of version 1 gets the present schema
//! when points are appended to it.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::algebra::reconstruct::ProbeLog;

use super::super::SolverError;
use super::cache::write_atomic;

const SCHEMA: &str = "rustred.tangent-sweep-points.v2";
const UNMARKED_SCHEMA: &str = "rustred.tangent-sweep-points.v1";
const CERTIFIED: &str = "certified";

/// A point and its values (`None` for a failed point).
pub(super) type ProbeRecord = (u64, Option<Vec<u64>>);

/// What is known at a point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PointValues {
    /// `None` for a failed point.
    pub(super) values: Option<Vec<u64>>,
    /// Whether the sweeps of the values were certified.
    pub(super) certified: bool,
}

/// Points per prime.
pub(super) type PointMap = BTreeMap<u64, BTreeMap<u64, PointValues>>;

/// The points `(prime, x)` of the values that were certified in this process.
pub(super) type CertifiedPoints = Arc<Mutex<HashSet<(u64, u64)>>>;

#[derive(Serialize, Deserialize, PartialEq)]
struct Header {
    schema: String,
    plan: String,
    outputs: usize,
}

impl Header {
    /// Whether the points are of this plan, in a known version.
    fn holds(&self, plan: &str, outputs: usize) -> bool {
        [SCHEMA, UNMARKED_SCHEMA].contains(&self.schema.as_str())
            && self.plan == plan
            && self.outputs == outputs
    }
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
    if !header.holds(plan, outputs) {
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
        let mut rest: Vec<&str> = words.collect();
        let certified = rest.last() == Some(&CERTIFIED);
        if certified {
            rest.pop();
        }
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
        if certified && values.is_none() {
            return Err(bad());
        }
        let point = PointValues { values, certified };
        insert(&mut map, prime, x, point)
            .map_err(|message| invalid(path, format!("line {}: {message}", number + 1)))?;
    }
    Ok(map)
}

fn insert(map: &mut PointMap, prime: u64, x: u64, point: PointValues) -> Result<(), String> {
    let points = map.entry(prime).or_default();
    match points.get_mut(&x) {
        Some(known) if known.values != point.values => Err(format!(
            "the point {x} of the prime {prime} has two different results"
        )),
        Some(known) => {
            known.certified |= point.certified;
            Ok(())
        }
        None => {
            points.insert(x, point);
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
    certified: CertifiedPoints,
}

impl PointStore {
    /// New points are appended to `file`; those in `certified` are marked.
    pub(super) fn new(
        plan: &str,
        outputs: usize,
        file: Option<PathBuf>,
        certified: CertifiedPoints,
    ) -> Self {
        Self {
            plan: plan.into(),
            outputs,
            map: PointMap::new(),
            file,
            certified,
        }
    }

    pub(super) fn merge(&mut self, other: PointMap) -> Result<(), SolverError> {
        for (prime, points) in other {
            for (x, point) in points {
                insert(&mut self.map, prime, x, point).map_err(SolverError::InvalidInput)?;
            }
        }
        Ok(())
    }

    pub(super) fn has(&self, prime: u64, x: u64) -> bool {
        self.map
            .get(&prime)
            .is_some_and(|points| points.contains_key(&x))
    }

    /// The values that are known, and how many of them are certified. (Failed
    /// points have none.)
    pub(super) fn counts(&self) -> (usize, usize) {
        let points = self.map.values().flat_map(BTreeMap::values);
        points
            .filter(|point| point.values.is_some())
            .fold((0, 0), |(values, certified), point| {
                (values + 1, certified + usize::from(point.certified))
            })
    }

    /// Certified points of one prime among these.
    pub(super) fn certified(&self, prime: u64, points: &[u64]) -> usize {
        let Some(map) = self.map.get(&prime) else {
            return 0;
        };
        points
            .iter()
            .filter(|x| map.get(x).is_some_and(|point| point.certified))
            .count()
    }

    /// Points of one prime.
    pub(super) fn at_prime(&self, prime: u64) -> usize {
        self.map.get(&prime).map_or(0, BTreeMap::len)
    }

    /// Append records to the file: the header when it is new, and after a torn
    /// line a new one. A file of another schema version is written anew. One writer
    /// at a time, also across processes: every writer holds the lock of the file
    /// `<file>.lock` beside it (whose inode stays when the file is written anew)
    /// from reading the file to the end of the write.
    fn append(&self, path: &Path, prime: u64, records: &[ProbeRecord]) -> std::io::Result<()> {
        let mut name = path.as_os_str().to_owned();
        name.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(PathBuf::from(name))?;
        lock.lock()?;
        let appended = self.append_locked(path, prime, records);
        lock.unlock()?;
        appended
    }

    fn append_locked(
        &self,
        path: &Path,
        prime: u64,
        records: &[ProbeRecord],
    ) -> std::io::Result<()> {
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
        let first = old[..complete]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        let header = Header {
            schema: SCHEMA.into(),
            plan: self.plan.clone(),
            outputs: self.outputs,
        };
        if first > 0 {
            let known: Option<Header> = serde_json::from_slice(&old[..first]).ok();
            if known.is_none_or(|known| !known.holds(&self.plan, self.outputs)) {
                return Err(std::io::Error::other("the file has points of another plan"));
            }
        }
        let header = serde_json::to_string(&header).map_err(std::io::Error::other)? + "\n";
        let current = old[..first] == *header.as_bytes();
        if !current {
            text += &header;
        }
        for (x, values) in records {
            let mut line = format!("{prime} {x}");
            match values {
                None => line.push_str(" failed"),
                Some(values) => {
                    for value in values {
                        let _ = write!(line, " {value}");
                    }
                    if self.is_certified(prime, *x) {
                        let _ = write!(line, " {CERTIFIED}");
                    }
                }
            }
            let sum = checksum(&line);
            text += &format!("{line} #{sum}\n");
        }
        if !current && complete > 0 {
            // The old lines stay as they are, after the new header.
            let (head, lines) = text.split_at(header.len());
            let bytes = [head.as_bytes(), &old[first..complete], lines.as_bytes()].concat();
            return write_atomic(path, &bytes).map_err(std::io::Error::other);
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

    fn is_certified(&self, prime: u64, x: u64) -> bool {
        self.certified
            .lock()
            .expect("certified")
            .contains(&(prime, x))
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
                    .map(|(&x, point)| (x, point.values.clone()))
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
            let point = PointValues {
                values: values.clone(),
                certified: values.is_some() && self.is_certified(prime, *x),
            };
            insert(&mut self.map, prime, *x, point).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(path: &Path, certified: &[(u64, u64)]) -> PointStore {
        let certified = Arc::new(Mutex::new(certified.iter().copied().collect()));
        PointStore::new("plan", 2, Some(path.to_path_buf()), certified)
    }

    fn scratch(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("tangent-points-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn point_files_resume_and_refuse() {
        let path = scratch("resume");
        let mut store = store(&path, &[(101, 5)]);
        store
            .record(101, &[(5, Some(vec![7, 8])), (6, None)])
            .unwrap();
        store.record(103, &[(5, Some(vec![1, 2]))]).unwrap();
        let read = read_points(&path, "plan", 2).unwrap();
        assert_eq!(read[&101][&5].values, Some(vec![7, 8]));
        assert_eq!(read[&101][&6].values, None);
        assert_eq!(read[&103].len(), 1);
        // The marks of the certified values.
        assert!(read[&101][&5].certified);
        assert!(!read[&101][&6].certified && !read[&103][&5].certified);
        // A torn line is left out, and cut before the next record.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("103 9 1");
        std::fs::write(&path, &text).unwrap();
        assert_eq!(read_points(&path, "plan", 2).unwrap(), read);
        store.record(103, &[(9, Some(vec![3, 4]))]).unwrap();
        let more = read_points(&path, "plan", 2).unwrap();
        assert_eq!(more[&103][&9].values, Some(vec![3, 4]));
        // Other plans, other counts, changed lines, contradictions.
        assert!(read_points(&path, "other", 2).is_err());
        assert!(read_points(&path, "plan", 3).is_err());
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(" 7 8 ", " 7 9 ")).unwrap();
        assert!(read_points(&path, "plan", 2).is_err());
        // A mark that was added by hand.
        std::fs::write(&path, text.replace(" 1 2 #", " 1 2 certified #")).unwrap();
        assert!(read_points(&path, "plan", 2).is_err());
        let mut other = PointMap::new();
        let point = PointValues {
            values: Some(vec![7, 9]),
            certified: true,
        };
        other.entry(101).or_default().insert(5, point);
        assert!(store.merge(other).is_err());
        assert!(store.has(101, 6) && !store.has(101, 7));
        assert_eq!((store.counts(), store.at_prime(103)), ((3, 1), 2));
        assert_eq!(store.certified(101, &[5, 6, 7]), 1);
        std::fs::remove_file(&path).unwrap();
    }

    /// Writers of one file in parallel (as several processes of one plan are): every
    /// point is kept.
    #[test]
    fn parallel_appends_keep_every_point() {
        let path = scratch("parallel");
        for round in 0..5 {
            let _ = std::fs::remove_file(&path);
            std::thread::scope(|scope| {
                for writer in 0..4u64 {
                    let path = path.clone();
                    scope.spawn(move || {
                        let mut own = store(&path, &[]);
                        for x in 0..50u64 {
                            // Values are residues of the prime 101.
                            let point = 1000 * writer + x;
                            own.record(101, &[(point, Some(vec![writer, x]))]).unwrap();
                        }
                    });
                }
            });
            let read = read_points(&path, "plan", 2).unwrap();
            assert_eq!(read[&101].len(), 200, "round {round}");
        }
        std::fs::remove_file(&path).unwrap();
        let mut lock = path.into_os_string();
        lock.push(".lock");
        std::fs::remove_file(lock).unwrap();
    }

    #[test]
    fn values_of_files_without_marks_are_not_certified() {
        let path = scratch("marks");
        // A file of the first version.
        let mut text =
            format!("{{\"schema\":\"{UNMARKED_SCHEMA}\",\"plan\":\"plan\",\"outputs\":2}}\n");
        let line = "101 5 7 8";
        text += &format!("{line} #{}\n", checksum(line));
        std::fs::write(&path, &text).unwrap();
        let read = read_points(&path, "plan", 2).unwrap();
        assert!(!read[&101][&5].certified);
        // The same value, certified elsewhere, is certified; the values must agree.
        let mut store = store(&path, &[(101, 9)]);
        store.merge(read.clone()).unwrap();
        assert_eq!(store.counts(), (1, 0));
        let mut again = read;
        again.get_mut(&101).unwrap().get_mut(&5).unwrap().certified = true;
        store.merge(again).unwrap();
        assert_eq!(store.counts(), (1, 1));
        // New points give the file the present schema and leave the old lines.
        store.record(101, &[(9, Some(vec![1, 2]))]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(&format!("{{\"schema\":\"{SCHEMA}\"")));
        let read = read_points(&path, "plan", 2).unwrap();
        assert!(!read[&101][&5].certified && read[&101][&9].certified);
        // Nothing is appended to the file of another plan, or to any other file.
        for other in [
            text.replace("\"plan\":\"plan\"", "\"plan\":\"other\""),
            text.replace("\"outputs\":2", "\"outputs\":3"),
            text.replace(SCHEMA, "rustred.tangent-sweep-points.v9"),
            "some text\n".to_owned(),
        ] {
            assert_ne!(other, text);
            std::fs::write(&path, &other).unwrap();
            assert!(store.record(101, &[(11, Some(vec![1, 2]))]).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
        }
        std::fs::remove_file(&path).unwrap();
    }
}

use crate::matrixfile::MatrixFile;
use crate::read_write::ReaderWriter;
use crate::roomname;
use std::collections::BTreeMap;
use std::io::Write;
use std::ops::Bound;
use std::path::PathBuf;

pub struct MatrixRoomDir<RW> {
    path: PathBuf,
    files: BTreeMap<u128, MatrixFile<RW>>,
}

impl MatrixRoomDir<crate::read_write::Write> {
    pub fn new_writer(path: PathBuf) -> std::io::Result<Self> {
        if !path.exists() {
            std::fs::create_dir(&path)?;
        }
        let mut s = Self {
            path,
            files: BTreeMap::new(),
        };
        s.reload_files()?;
        Ok(s)
    }

    pub fn reload_files(&mut self) -> std::io::Result<()> {
        let events_dir = self.path.join("events");
        if !events_dir.exists() {
            return Ok(());
        }
        for entry in events_dir.read_dir()? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                let name = path.file_name().unwrap().to_string_lossy();
                if let Some(ts_str) = name.strip_suffix(".jsonl") {
                    if let Ok(ts) = ts_str.parse::<u128>() {
                        let matrix_file = MatrixFile::new_writer(path)?;
                        self.files.insert(ts, matrix_file);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn write_event(&mut self, event: &str, timestamp: u128) -> std::io::Result<()> {
        let events_dir = self.path.join("events");
        if !events_dir.exists() {
            std::fs::create_dir(&events_dir)?;
        }
        let file_timestamp = self.files.range(..=timestamp).last().map(|(ts, _)| *ts);
        let file = if let Some(file_timestamp) = file_timestamp {
            self.files.get_mut(&file_timestamp).unwrap()
        } else {
            let path = events_dir.join(format!("{timestamp}.jsonl"));
            let mf = MatrixFile::new_writer(path)?;
            self.files.insert(timestamp, mf);
            self.files.get_mut(&timestamp).unwrap()
        };
        file.write_all(event.as_bytes())
    }

    /// Append a state event (m.room.member, m.room.name, …) to
    /// `state/<timestamp>.jsonl` inside the room directory.
    pub fn write_state_event(&mut self, event: &str, timestamp: u128) -> std::io::Result<()> {
        let state_dir = self.path.join("state");
        if !state_dir.exists() {
            std::fs::create_dir(&state_dir)?;
        }
        let path = state_dir.join(format!("{timestamp}.jsonl"));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(event.as_bytes())
    }
}

impl MatrixRoomDir<crate::read_write::Read> {
    pub fn new_reader(path: PathBuf) -> std::io::Result<Self> {
        if !path.exists() {
            std::fs::create_dir(&path)?;
        }
        let mut s = Self {
            path,
            files: BTreeMap::new(),
        };
        s.reload_files()?;
        Ok(s)
    }

    pub fn reload_files(&mut self) -> std::io::Result<()> {
        let events_dir = self.path.join("events");
        if !events_dir.exists() {
            return Ok(());
        }
        for entry in events_dir.read_dir()? {
            let entry = entry?;
            if entry.path().is_file() {
                self.add_file(entry.path())?;
            }
        }
        Ok(())
    }

    pub fn add_file(&mut self, path: PathBuf) -> std::io::Result<()> {
        let name = path.file_name().unwrap().to_string_lossy();
        if let Some(ts_str) = name.strip_suffix(".jsonl") {
            if let Ok(ts) = ts_str.parse::<u128>() {
                let matrix_file = MatrixFile::new_reader(path)?;
                self.files.insert(ts, matrix_file);
            }
        }
        Ok(())
    }

    /// Return all state event lines from `state/*.jsonl`, sorted chronologically.
    pub fn state_events(&self) -> Vec<String> {
        let state_dir = self.path.join("state");
        let mut paths: Vec<_> = std::fs::read_dir(&state_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        paths.sort();
        paths
            .into_iter()
            .flat_map(|p| {
                std::fs::read_to_string(p)
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

impl<RW: ReaderWriter> MatrixRoomDir<RW> {
    pub fn name(&self) -> String {
        let encoded = self.path.file_name().unwrap().to_string_lossy();
        roomname::decode(&encoded)
    }

    pub fn messages(&self, follow: bool) -> RoomMessageIterator {
        // iterate over each events file yielding the messages line by line
        RoomMessageIterator {
            files: self
                .files
                .iter()
                .map(|(k, v)| (*k, MatrixFile::new_reader(v.path.clone()).unwrap()))
                .collect(),
            current_file: None,
            closed: false,
            follow,
        }
    }

    pub fn message_files(&self) -> Vec<&MatrixFile<RW>> {
        self.files.values().collect()
    }
}

#[derive(Debug)]
pub struct RoomMessageIterator {
    files: BTreeMap<u128, MatrixFile<crate::read_write::Read>>,
    current_file: Option<(u128, crate::matrixfile::FileMessageIterator)>,
    closed: bool,
    follow: bool,
}

impl Iterator for RoomMessageIterator {
    type Item = Option<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.closed {
            return None;
        }

        if let Some((current_ts, current_iter)) = &mut self.current_file {
            if let Some(msg) = current_iter.next() {
                Some(msg)
            } else {
                let next_file = self
                    .files
                    .range((Bound::Excluded(*current_ts), Bound::Unbounded))
                    .next();
                if let Some(next_file) = next_file {
                    self.current_file = Some((*next_file.0, next_file.1.messages(self.follow)));
                    self.next()
                } else {
                    self.current_file = None;
                    self.closed = true;
                    None
                }
            }
        } else {
            let next_file = self.files.iter().next();
            if let Some(next_file) = next_file {
                self.current_file = Some((*next_file.0, next_file.1.messages(self.follow)));
                self.next()
            } else {
                None
            }
        }
    }
}

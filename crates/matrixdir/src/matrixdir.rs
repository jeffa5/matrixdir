use crate::lockfile::LockFile;
use crate::matrixroomdir::MatrixRoomDir;
use crate::read_write::ReaderWriter;
use crate::roomname;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

pub struct MatrixDir<RW> {
    path: PathBuf,
    // optional as we don't need it to read
    _lockfile: Option<LockFile>,
    rooms: BTreeMap<String, MatrixRoomDir<RW>>,
}

impl MatrixDir<crate::read_write::Write> {
    pub fn new_writer(path: PathBuf) -> std::io::Result<Self> {
        if !path.exists() {
            std::fs::create_dir(&path)?;
        }

        let lockfile = LockFile::try_create(path.join("lock.pid"))?;
        let mut s = Self {
            path,
            _lockfile: Some(lockfile),
            rooms: BTreeMap::new(),
        };
        s.reload_rooms()?;

        Ok(s)
    }

    pub fn reload_rooms(&mut self) -> std::io::Result<()> {
        for entry in self.path.read_dir()? {
            let entry = entry?;
            if entry.path().is_dir() && entry.file_name() != "contacts" {
                let room = MatrixRoomDir::new_writer(entry.path())?;
                let room_name = room.name();
                self.rooms.insert(room_name, room);
            }
        }
        Ok(())
    }

    pub fn write_event(
        &mut self,
        event: &str,
        room_name: String,
        timestamp: u128,
    ) -> std::io::Result<()> {
        // TODO: extract room from event and use that for rooms lookup
        let encoded = roomname::encode(&room_name);
        let room = self
            .rooms
            .entry(room_name)
            .or_insert_with(|| MatrixRoomDir::new_writer(self.path.join(&encoded)).unwrap());
        room.write_event(event, timestamp)
    }

    pub fn write_state_event(
        &mut self,
        event: &str,
        room_name: String,
        timestamp: u128,
    ) -> std::io::Result<()> {
        let encoded = roomname::encode(&room_name);
        let room = self
            .rooms
            .entry(room_name)
            .or_insert_with(|| MatrixRoomDir::new_writer(self.path.join(&encoded)).unwrap());
        room.write_state_event(event, timestamp)
    }

    /// Write a contact profile JSON string to `contacts/<uuid>.json`.
    pub fn write_contact(&mut self, uuid: &str, json: &str) -> std::io::Result<()> {
        let contacts_dir = self.path.join("contacts");
        if !contacts_dir.exists() {
            std::fs::create_dir(&contacts_dir)?;
        }
        let path = contacts_dir.join(format!("{uuid}.json"));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(json.as_bytes())
    }
}

impl MatrixDir<crate::read_write::Read> {
    pub fn reload_rooms(&mut self) -> std::io::Result<()> {
        for entry in self.path.read_dir()? {
            let entry = entry?;
            if entry.path().is_dir() && entry.file_name() != "contacts" {
                let room = MatrixRoomDir::new_reader(entry.path())?;
                let room_name = room.name();
                self.rooms.insert(room_name, room);
            }
        }
        Ok(())
    }

    pub fn new_reader(path: PathBuf) -> std::io::Result<Self> {
        if !path.exists() {
            std::fs::create_dir(&path)?;
        }

        let mut s = Self {
            path,
            _lockfile: None,
            rooms: BTreeMap::new(),
        };
        s.reload_rooms()?;
        Ok(s)
    }

    /// List UUIDs of all contacts stored in `contacts/`.
    pub fn contact_uuids(&self) -> Vec<String> {
        let contacts_dir = self.path.join("contacts");
        std::fs::read_dir(&contacts_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".json").map(str::to_owned)
            })
            .collect()
    }

    /// Read the JSON string for a contact by UUID.
    pub fn read_contact(&self, uuid: &str) -> std::io::Result<String> {
        let path = self.path.join("contacts").join(format!("{uuid}.json"));
        std::fs::read_to_string(path)
    }
}

impl<RW: ReaderWriter> MatrixDir<RW> {
    pub fn rooms(&self) -> Vec<&MatrixRoomDir<RW>> {
        self.rooms.values().collect()
    }

    pub fn attachment_dir(&self, room_name: &str) -> PathBuf {
        self.path.join(roomname::encode(room_name)).join("attachments")
    }
}

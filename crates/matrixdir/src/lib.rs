mod lockfile;
mod matrixdir;
mod matrixfile;
mod matrixroomdir;
mod read_write;
pub mod roomname;
mod watcher;

pub use matrixdir::MatrixDir;
pub type MatrixDirReader = matrixdir::MatrixDir<read_write::Read>;
pub type MatrixDirWriter = matrixdir::MatrixDir<read_write::Write>;
pub use matrixfile::FileMessageIterator;
pub use matrixfile::MatrixFile;
pub use matrixroomdir::MatrixRoomDir;
pub use matrixroomdir::RoomMessageIterator;
pub use watcher::MatrixDirWatcher;
pub use watcher::MatrixEventHandler;

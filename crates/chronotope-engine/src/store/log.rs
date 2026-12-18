use crate::command::Revision;
use chronotope_core::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub trait RevisionLog: Send + Sync {
    fn append(&mut self, rev: &Revision) -> Result<()>;
    fn read_all(&self) -> Result<Vec<Revision>>;
    /// 前回の呼び出し（初回はログの先頭）より後に追記された Revision。
    /// 自分の `append` で書いた分は含めない。別のプロセスが同じログへ書く場合に、それを取り込むために使う。
    fn read_new(&mut self) -> Result<Vec<Revision>> {
        Ok(vec![])
    }
    /// `read_new` で読む Revision がありそうか（ファイルが伸びたか）。軽い確認だけで、読まない。
    fn has_new(&self) -> bool {
        false
    }
    /// 書き込み途中で落ちたプロセスが残した末尾の書きかけの行を直す。排他して、追記の前に呼ぶ。
    fn repair(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct MemoryLog {
    revisions: Vec<Revision>,
}

impl RevisionLog for MemoryLog {
    fn append(&mut self, rev: &Revision) -> Result<()> {
        self.revisions.push(rev.clone());
        Ok(())
    }
    fn read_all(&self) -> Result<Vec<Revision>> {
        Ok(self.revisions.clone())
    }
}

/// JSON Lines 形式の追記ログ。1 行 = 1 Revision。
///
/// 同じファイルへ複数のプロセスが書く場合は、呼び出し側が排他してから `read_new` と `append` を呼ぶ
/// （[`crate::KnowledgeBase`] が保存先のロックで行う）。追記は O_APPEND なので、ほかのプロセスが書いた後でも末尾に付く。
pub struct JsonlLog {
    path: PathBuf,
    file: File,
    fsync: bool,
    /// ここまでのバイトは読み込み済み（自分の追記を含む）。
    offset: u64,
}

impl JsonlLog {
    /// ログを開く。末尾の書きかけの行を直すので、ほかのプロセスが書き込み中でないときに呼ぶ。
    pub fn open(path: &Path, fsync: bool) -> Result<Self> {
        recover_tail(path)?;
        let file = OpenOptions::new().create(true).append(true).open(path).map_err(|e| Error::Storage(format!("open {}: {e}", path.display())))?;
        Ok(JsonlLog { path: path.to_path_buf(), file, fsync, offset: 0 })
    }

    fn len(&self) -> u64 {
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }
}

/// クラッシュで末尾に残った書きかけの行（改行で終わっていない行）を処理する。
/// 行として完結した Revision なら改行を補い、読めなければ切り捨てる。
/// 切り捨てた Revision はコミット完了（append の戻り）前だったので、呼び出し元には失敗として見えていた。
fn recover_tail(path: &Path) -> Result<()> {
    let io = |e: std::io::Error| Error::Storage(format!("recover {}: {e}", path.display()));
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io(e)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io)?;
    if bytes.is_empty() || bytes.ends_with(b"\n") {
        return Ok(());
    }
    let cut = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    if serde_json::from_slice::<Revision>(&bytes[cut..]).is_ok() {
        file.write_all(b"\n").map_err(io)?;
    } else {
        tracing::warn!(path = %path.display(), bytes = bytes.len() - cut, "discarding a partially written revision at the end of the log");
        file.set_len(cut as u64).map_err(io)?;
    }
    file.sync_all().map_err(io)?;
    Ok(())
}

impl RevisionLog for JsonlLog {
    fn append(&mut self, rev: &Revision) -> Result<()> {
        let mut line = serde_json::to_vec(rev).map_err(|e| Error::Storage(e.to_string()))?;
        line.push(b'\n');
        let io = |e: std::io::Error| Error::Storage(format!("write {}: {e}", self.path.display()));
        // 1 行をまとめて書く（途中で失敗しても、書きかけはバッファに残らず、次の `repair` で直る）。
        self.file.write_all(&line).map_err(io)?;
        if self.fsync {
            self.file.sync_data().map_err(io)?;
        }
        // 自分の追記は適用済みなので、読み込み済みとして扱う（排他中なので、この間にほかのプロセスは書かない）。
        self.offset = self.len();
        Ok(())
    }

    fn read_new(&mut self) -> Result<Vec<Revision>> {
        let io = |e: std::io::Error| Error::Storage(format!("read {}: {e}", self.path.display()));
        let mut file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(io(e)),
        };
        file.seek(SeekFrom::Start(self.offset)).map_err(io)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io)?;
        // 改行で終わっていない末尾は書きかけなので、次の機会に読む。
        let Some(end) = bytes.iter().rposition(|b| *b == b'\n').map(|i| i + 1) else { return Ok(vec![]) };
        let mut out = Vec::new();
        for (i, line) in bytes[..end].split(|b| *b == b'\n').enumerate() {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let rev = serde_json::from_slice::<Revision>(line)
                .map_err(|e| Error::Storage(format!("corrupt revision log line {} after byte {}: {e}", i + 1, self.offset)))?;
            out.push(rev);
        }
        self.offset += end as u64;
        Ok(out)
    }

    fn has_new(&self) -> bool {
        self.len() > self.offset
    }

    fn repair(&mut self) -> Result<()> {
        let io = |e: std::io::Error| Error::Storage(format!("read {}: {e}", self.path.display()));
        let mut file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(e)),
        };
        // ふだんは最後の 1 バイトを見るだけ。
        if file.seek(SeekFrom::End(-1)).is_err() {
            return Ok(());
        }
        let mut last = [0u8; 1];
        file.read_exact(&mut last).map_err(io)?;
        if last[0] == b'\n' {
            return Ok(());
        }
        recover_tail(&self.path)
    }

    fn read_all(&self) -> Result<Vec<Revision>> {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::Storage(e.to_string())),
        };
        let mut out = Vec::new();
        for (i, line) in BufReader::new(file).lines().enumerate() {
            let line = line.map_err(|e| Error::Storage(e.to_string()))?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Revision>(&line) {
                Ok(r) => out.push(r),
                // 末尾の書きかけ行は open 時に処理済み。途中の破損はエラー。
                Err(e) => {
                    return Err(Error::Storage(format!("corrupt revision log line {}: {e}", i + 1)));
                }
            }
        }
        Ok(out)
    }
}

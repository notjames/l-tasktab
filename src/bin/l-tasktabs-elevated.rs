//! Root-side PTY broker. It is started by sudo and accepts one authenticated
//! user connection over a private Unix socket.

#[path = "../broker_protocol.rs"]
mod broker_protocol;

use std::collections::HashMap;
use std::ffi::CString;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{bail, Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use broker_protocol::{read_frame, write_frame};

const APP_NAME: &str = "l-tasktabs";
const MAX_COMMAND: usize = 16 * 1024;
const MAX_CWD: usize = 4096;
const MAX_ENV_ENTRIES: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request
{
  Hello { nonce: String },
  Ping,
  Spawn {
    request_id: u64,
    shell: String,
    command: String,
    cwd: String,
    env: std::collections::BTreeMap<String, String>,
    rows: u16,
    cols: u16,
  },
  Input { session_id: String, data: Vec<u8> },
  Resize { session_id: String, rows: u16, cols: u16 },
  Close { session_id: String },
  Shutdown,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response
{
  Ready,
  Pong,
  Spawned { request_id: u64, session_id: String },
  Output { session_id: String, data: Vec<u8> },
  Exited { session_id: String },
  Ok,
  Error { message: String },
}

struct BrokerSession
{
  master: Box<dyn MasterPty + Send>,
  writer: Box<dyn Write + Send>,
  child: Box<dyn Child + Send + Sync>,
}

type OutputWriter = Arc<Mutex<UnixStream>>;
type Sessions = Arc<Mutex<HashMap<String, BrokerSession>>>;

fn current_uid() -> u32
{
  unsafe { libc::geteuid() }
}

fn peer_uid(stream: &UnixStream) -> Result<u32>
{
  let mut credentials = libc::ucred {
    pid: 0,
    uid: 0,
    gid: 0,
  };
  let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
  let result = unsafe {
    libc::getsockopt(
      stream.as_raw_fd(),
      libc::SOL_SOCKET,
      libc::SO_PEERCRED,
      (&mut credentials as *mut libc::ucred).cast(),
      &mut length,
    )
  };
  if result != 0
  {
    return Err(std::io::Error::last_os_error()).context("read broker peer credentials");
  }
  Ok(credentials.uid)
}

fn validate_socket_parent(path: &Path, uid: u32) -> Result<()>
{
  let parent = path.parent().context("broker socket has no parent")?;
  let metadata = fs::metadata(parent).context("stat broker socket directory")?;
  if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0
  {
    bail!("broker socket directory must be a private directory owned by the user");
  }
  Ok(())
}

fn validate_path(value: &str, max: usize, label: &str) -> Result<()>
{
  if value.is_empty() || value.len() > max || value.as_bytes().contains(&0)
  {
    bail!("invalid {label}");
  }
  Ok(())
}

fn validate_spawn(
  shell: &str,
  command: &str,
  cwd: &str,
  env: &std::collections::BTreeMap<String, String>,
) -> Result<()>
{
  validate_path(shell, MAX_CWD, "shell")?;
  validate_path(command, MAX_COMMAND, "command")?;
  validate_path(cwd, MAX_CWD, "working directory")?;
  if !Path::new(shell).is_absolute() || !Path::new(cwd).is_absolute()
  {
    bail!("shell and working directory must be absolute paths");
  }
  if env.len() > MAX_ENV_ENTRIES
  {
    bail!("too many environment entries");
  }
  for (key, value) in env
  {
    if key.is_empty()
      || key.len() > 256
      || value.len() > 16 * 1024
      || key.as_bytes().contains(&0)
      || value.as_bytes().contains(&0)
      || !matches!(key.as_str(), "TERM" | "COLORTERM" | "LANG")
        && !key.starts_with("LC_")
    {
      bail!("unsafe environment entry");
    }
  }
  Ok(())
}

fn chown_socket(path: &Path, uid: u32) -> Result<()>
{
  let path = CString::new(path.as_os_str().as_encoded_bytes())
    .context("encode broker socket path")?;
  let result = unsafe { libc::chown(path.as_ptr(), uid, u32::MAX) };
  if result != 0
  {
    return Err(std::io::Error::last_os_error()).context("assign broker socket to user");
  }
  Ok(())
}

fn send(writer: &OutputWriter, response: &Response) -> Result<()>
{
  let mut stream = writer.lock().map_err(|_| anyhow::anyhow!("broker writer poisoned"))?;
  write_frame(&mut *stream, response)
}

fn spawn_session(
  writer: OutputWriter,
  shell: String,
  command: String,
  cwd: String,
  env: std::collections::BTreeMap<String, String>,
  rows: u16,
  cols: u16,
) -> Result<(String, BrokerSession)>
{
  validate_spawn(&shell, &command, &cwd, &env)?;
  let session_id = Uuid::new_v4().to_string();
  let pty = native_pty_system();
  let pair = pty.openpty(PtySize {
    rows: rows.clamp(2, 500),
    cols: cols.clamp(2, 500),
    pixel_width: 0,
    pixel_height: 0,
  }).context("open elevated PTY")?;
  let mut command_builder = CommandBuilder::new(&shell);
  command_builder.cwd(cwd);
  for (key, value) in env
  {
    command_builder.env(key, value);
  }
  command_builder.args(["-lic", &format!("exec {command}")]);
  let child = pair.slave.spawn_command(command_builder).context("spawn elevated command")?;
  drop(pair.slave);
  let reader = pair.master.try_clone_reader().context("clone elevated PTY reader")?;
  let master = pair.master;
  let writer_for_reader = Arc::clone(&writer);
  let id_for_reader = session_id.clone();
  thread::Builder::new()
    .name(format!("ltt-broker-pty-{id_for_reader}"))
    .spawn(move || {
      let mut reader = reader;
      let mut buffer = [0u8; 8192];
      loop
      {
        match reader.read(&mut buffer)
        {
          Ok(0) => break,
          Ok(length) => {
            if send(&writer_for_reader, &Response::Output {
              session_id: id_for_reader.clone(),
              data: buffer[..length].to_vec(),
            }).is_err()
            {
              break;
            }
          }
          Err(_) => break,
        }
      }
      let _ = send(&writer_for_reader, &Response::Exited {
        session_id: id_for_reader,
      });
    })
    .context("start elevated PTY reader")?;
  let writer_for_session = master.take_writer().context("take elevated PTY writer")?;
  Ok((session_id, BrokerSession {
    master,
    writer: writer_for_session,
    child,
  }))
}

fn handle_client(
  mut stream: UnixStream,
  expected_uid: u32,
  expected_nonce: &str,
  sessions: Sessions,
) -> Result<()>
{
  if peer_uid(&stream)? != expected_uid
  {
    bail!("broker client UID does not match");
  }
  let hello: Request = read_frame(&mut stream)?.context("missing broker hello")?;
  match hello
  {
    Request::Hello { nonce } if nonce == expected_nonce => {}
    _ => bail!("invalid broker hello"),
  }
  let writer = Arc::new(Mutex::new(stream.try_clone()?));
  write_frame(&mut stream, &Response::Ready)?;
  let mut owned_sessions = Vec::new();
  loop
  {
    let Some(request) = read_frame(&mut stream)? else { break };
    let result = match request
    {
      Request::Hello { .. } => Err(anyhow::anyhow!("hello is only valid as the first request")),
      Request::Ping => send(&writer, &Response::Pong),
      Request::Spawn {
        request_id,
        shell,
        command,
        cwd,
        env,
        rows,
        cols,
      } => match spawn_session(Arc::clone(&writer), shell, command, cwd, env, rows, cols)
      {
        Ok((session_id, session)) => {
          let response = Response::Spawned {
            request_id,
            session_id: session_id.clone(),
          };
          let stored_id = session_id.clone();
          sessions.lock().map_err(|_| anyhow::anyhow!("broker sessions poisoned"))?
            .insert(stored_id, session);
          owned_sessions.push(session_id);
          send(&writer, &response)
        }
        Err(err) => send(&writer, &Response::Error {
          message: format!("spawn failed: {err:#}"),
        }),
      },
      Request::Input { session_id, data } => {
        if data.len() > broker_protocol::MAX_FRAME
        {
          send(&writer, &Response::Error {
            message: "input frame is too large".into(),
          })
        }
        else if let Some(mut sessions) = sessions.lock().ok()
          && let Some(session) = sessions.get_mut(&session_id)
        {
          session.writer.write_all(&data).and_then(|_| session.writer.flush())
            .map_err(Into::into)
        }
        else
        {
          send(&writer, &Response::Error {
            message: "unknown session".into(),
          })
        }
      }
      Request::Resize { session_id, rows, cols } => {
        match sessions.lock()
        {
          Ok(mut sessions) => match sessions.get_mut(&session_id)
          {
            Some(session) => session.master.resize(PtySize {
              rows: rows.clamp(2, 500),
              cols: cols.clamp(2, 500),
              pixel_width: 0,
              pixel_height: 0,
            }).map_err(|err| anyhow::anyhow!("resize failed: {err}")),
            None => Err(anyhow::anyhow!("unknown session")),
          },
          Err(_) => Err(anyhow::anyhow!("broker sessions poisoned")),
        }
      }
      Request::Close { session_id } => {
        match sessions.lock()
        {
          Ok(mut sessions) => match sessions.remove(&session_id)
          {
            Some(mut session) => {
              owned_sessions.retain(|id| id != &session_id);
              let _ = session.child.kill();
              send(&writer, &Response::Ok)
            }
            None => send(&writer, &Response::Error {
              message: "unknown session".into(),
            }),
          },
          Err(_) => Err(anyhow::anyhow!("broker sessions poisoned")),
        }
      }
      Request::Shutdown => {
        let mut sessions = sessions.lock().map_err(|_| anyhow::anyhow!("broker sessions poisoned"))?;
        for session_id in owned_sessions.drain(..)
        {
          if let Some(mut session) = sessions.remove(&session_id)
          {
            let _ = session.child.kill();
          }
        }
        send(&writer, &Response::Ok)?;
        break;
      }
    };
    if let Err(err) = result
    {
      send(&writer, &Response::Error {
        message: err.to_string(),
      })?;
    }
  }
  if let Ok(mut sessions) = sessions.lock()
  {
    for session_id in owned_sessions
    {
      if let Some(mut session) = sessions.remove(&session_id)
      {
        let _ = session.child.kill();
      }
    }
  }
  Ok(())
}

fn run(socket_path: PathBuf, expected_uid: u32, expected_nonce: String) -> Result<()>
{
  if current_uid() != 0
  {
    bail!("{APP_NAME} elevated broker must be started by sudo");
  }
  validate_socket_parent(&socket_path, expected_uid)?;
  if socket_path.exists()
  {
    let metadata = fs::symlink_metadata(&socket_path)?;
    if !metadata.file_type().is_socket()
      || (metadata.uid() != expected_uid && metadata.uid() != 0)
    {
      bail!("refusing to replace an unexpected broker socket");
    }
    fs::remove_file(&socket_path).context("remove stale broker socket")?;
  }
  let listener = UnixListener::bind(&socket_path).context("bind broker socket")?;
  chown_socket(&socket_path, expected_uid)?;
  fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
    .context("secure broker socket")?;
  let sessions = Sessions::new(Mutex::new(HashMap::new()));
  loop
  {
    let (stream, _) = listener.accept().context("accept broker client")?;
    let sessions = Arc::clone(&sessions);
    let nonce = expected_nonce.clone();
    thread::Builder::new()
      .name("ltt-broker-client".into())
      .spawn(move || {
        if let Err(err) = handle_client(stream, expected_uid, &nonce, sessions)
        {
          eprintln!("{APP_NAME}: broker client: {err:#}");
        }
      })
      .context("start broker client")?;
  }
}

fn parse_args() -> Result<(PathBuf, u32, String)>
{
  let mut args = env::args_os().skip(1);
  let socket = args.next().context("missing --socket")?;
  let uid = args.next().context("missing --uid")?;
  let nonce = args.next().context("missing --nonce")?;
  if args.next().is_some()
  {
    bail!("unexpected broker argument");
  }
  Ok((
    PathBuf::from(socket),
    uid.to_str().context("UID is not UTF-8")?.parse().context("invalid UID")?,
    nonce.to_str().context("nonce is not UTF-8")?.to_string(),
  ))
}

fn main() -> ExitCode
{
  let result = parse_args().and_then(|(socket, uid, nonce)| run(socket, uid, nonce));
  match result
  {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      eprintln!("{APP_NAME}: elevated broker: {err:#}");
      ExitCode::FAILURE
    }
  }
}

use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::broker_protocol::{read_frame, write_frame};

#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request
{
  Hello { nonce: String },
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
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response
{
  Ready,
  Spawned { request_id: u64, session_id: String },
  Output { session_id: String, data: Vec<u8> },
  Exited { session_id: String },
  Error { message: String },
}

pub fn broker_available() -> bool
{
  env::var_os("LTT_BROKER_SOCKET").is_some()
    && env::var_os("LTT_BROKER_NONCE").is_some()
}

pub fn broker_socket() -> Option<String>
{
  env::var("LTT_BROKER_SOCKET").ok()
}

pub fn broker_nonce() -> Option<String>
{
  env::var("LTT_BROKER_NONCE").ok()
}

fn terminal_size() -> (u16, u16)
{
  let mut size = libc::winsize {
    ws_row: 0,
    ws_col: 0,
    ws_xpixel: 0,
    ws_ypixel: 0,
  };
  let result = unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut size) };
  if result == 0 && size.ws_row > 0 && size.ws_col > 0
  {
    (size.ws_row, size.ws_col)
  }
  else
  {
    (24, 80)
  }
}

fn run_relay(args: &[String]) -> Result<()>
{
  if args.len() != 7
  {
    bail!("broker relay expects socket, nonce, shell, cwd, and command");
  }
  let socket = &args[2];
  let nonce = &args[3];
  let shell = &args[4];
  let cwd = &args[5];
  let command = &args[6];
  let (rows, cols) = terminal_size();
  let mut stream = UnixStream::connect(socket).context("connect to elevation broker")?;
  write_frame(&mut stream, &Request::Hello {
    nonce: nonce.clone(),
  })?;
  match read_frame::<_, Response>(&mut stream)?.context("broker closed during hello")?
  {
    Response::Ready => {}
    Response::Error { message } => bail!("broker rejected hello: {message}"),
    _ => bail!("invalid broker hello response"),
  }
  write_frame(&mut stream, &Request::Spawn {
    request_id: 1,
    shell: shell.clone(),
    command: command.clone(),
    cwd: cwd.clone(),
    env: std::collections::BTreeMap::new(),
    rows,
    cols,
  })?;
  let session_id = match read_frame::<_, Response>(&mut stream)?
    .context("broker closed during spawn")?
  {
    Response::Spawned { request_id: 1, session_id } => session_id,
    Response::Error { message } => bail!("broker spawn failed: {message}"),
    _ => bail!("invalid broker spawn response"),
  };

  let input_stream = Arc::new(Mutex::new(stream.try_clone()?));
  let input_session = session_id.clone();
  thread::spawn(move || {
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut buffer = [0u8; 8192];
    let mut last_size = (rows, cols);
    loop
    {
      match stdin.read(&mut buffer)
      {
        Ok(0) | Err(_) => break,
        Ok(length) => {
          let Ok(mut stream) = input_stream.lock()
          else {
            break;
          };
          let size = terminal_size();
          if size != last_size
          {
            if write_frame(&mut *stream, &Request::Resize {
              session_id: input_session.clone(),
              rows: size.0,
              cols: size.1,
            }).is_err()
            {
              break;
            }
            last_size = size;
          }
          if write_frame(&mut *stream, &Request::Input {
            session_id: input_session.clone(),
            data: buffer[..length].to_vec(),
          }).is_err()
          {
            break;
          }
        }
      }
    }
  });

  let mut stdout = io::stdout().lock();
  loop
  {
    match read_frame::<_, Response>(&mut stream)?.context("broker connection closed")?
    {
      Response::Output { session_id: id, data } if id == session_id => {
        stdout.write_all(&data)?;
        stdout.flush()?;
      }
      Response::Exited { session_id: id } if id == session_id => break,
      Response::Error { message } => bail!("broker error: {message}"),
      _ => {}
    }
  }
  let _ = write_frame(&mut stream, &Request::Close { session_id });
  Ok(())
}

pub fn run_if_requested() -> Option<ExitCode>
{
  let args: Vec<String> = env::args().collect();
  if args.get(1).map(String::as_str) != Some("--broker-relay")
  {
    return None;
  }
  Some(match run_relay(&args)
  {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      eprintln!("l-tasktabs: broker relay: {err:#}");
      ExitCode::FAILURE
    }
  })
}

use std::io::{self, Read, Write};

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Serialize};

pub const MAX_FRAME: usize = 1024 * 1024;

pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>>
{
  let mut length = [0u8; 4];
  match reader.read_exact(&mut length)
  {
    Ok(()) => {}
    Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
    Err(err) => return Err(err).context("read broker frame length"),
  }
  let length = u32::from_be_bytes(length) as usize;
  if length == 0 || length > MAX_FRAME
  {
    bail!("invalid broker frame length: {length}");
  }
  let mut payload = vec![0u8; length];
  reader.read_exact(&mut payload).context("read broker frame")?;
  serde_json::from_slice(&payload).context("decode broker frame")
    .map(Some)
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()>
{
  let payload = serde_json::to_vec(value).context("encode broker frame")?;
  if payload.is_empty() || payload.len() > MAX_FRAME
  {
    bail!("broker frame is too large");
  }
  let length = u32::try_from(payload.len()).context("broker frame length overflow")?;
  writer.write_all(&length.to_be_bytes()).context("write broker frame length")?;
  writer.write_all(&payload).context("write broker frame")?;
  writer.flush().context("flush broker frame")
}

#[cfg(test)]
mod tests
{
  use super::{read_frame, write_frame};
  use serde::{Deserialize, Serialize};

  #[derive(Debug, PartialEq, Serialize, Deserialize)]
  struct Message
  {
    text: String,
  }

  #[test]
  fn round_trips_a_frame()
  {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &Message { text: "hello".into() }).unwrap();
    let message: Option<Message> = read_frame(&mut bytes.as_slice()).unwrap();
    assert_eq!(message, Some(Message { text: "hello".into() }));
  }

  #[test]
  fn rejects_oversized_frames()
  {
    let bytes = (super::MAX_FRAME as u32 + 1).to_be_bytes();
    let error = read_frame::<_, Message>(&mut bytes.as_slice()).unwrap_err();
    assert!(error.to_string().contains("invalid broker frame length"));
  }
}

//! Fresh identifiers: lowercase Crockford-base32 ULIDs.
//!
//! Task ids are `tm-` plus the first 16 ULID characters (48-bit millisecond
//! time and 30 random bits); a collision is still harmless, because a task
//! ref is created only by a CAS that requires the ref to be absent. Op ids
//! are `op-` plus the full 26-character ULID.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tomte_core::ids::OpId;

use crate::error::{Result, io_at};

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Milliseconds since the Unix epoch (0 if the clock is before it).
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn ulid() -> Result<String> {
    let urandom = Path::new("/dev/urandom");
    let mut random = [0u8; 10];
    File::open(urandom)
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(io_at(urandom))?;
    let mut random_bits = 0u128;
    for byte in random {
        random_bits = (random_bits << 8) | u128::from(byte);
    }
    let value = (u128::from(now_ms() & 0xffff_ffff_ffff) << 80) | random_bits;
    let mut out = String::with_capacity(26);
    for i in (0..26u32).rev() {
        let index = usize::try_from((value >> (5 * i)) & 31).unwrap_or(0);
        out.push(char::from(*ALPHABET.get(index).unwrap_or(&b'0')));
    }
    Ok(out)
}

/// A fresh task id, `tm-<16 chars>`.
pub fn new_task_id() -> Result<String> {
    let id = ulid()?;
    Ok(format!("tm-{}", id.get(..16).unwrap_or(&id)))
}

/// A fresh op id, `op-<26 chars>`.
pub fn new_op_id() -> Result<OpId> {
    Ok(OpId::new(format!("op-{}", ulid()?))?)
}

/// A fresh Attempt id, `att-<26 chars>`.
pub fn new_attempt_id() -> Result<tomte_core::ids::AttemptId> {
    Ok(tomte_core::ids::AttemptId::new(format!("att-{}", ulid()?))?)
}

/// A fresh Launch id, `l-<26 chars>`: unit-, hostname- and file-name-safe.
pub fn new_launch_id() -> Result<tomte_core::ids::LaunchId> {
    Ok(tomte_core::ids::LaunchId::new(format!("l-{}", ulid()?))?)
}

/// Whether `id` has the task id shape (`tm-` and 16 base32 characters).
pub fn is_task_id(id: &str) -> bool {
    id.strip_prefix("tm-")
        .is_some_and(|rest| rest.len() == 16 && rest.bytes().all(|b| ALPHABET.contains(&b)))
}

/// Whether `id` has the op id shape.
pub fn is_op_id(id: &str) -> bool {
    id.strip_prefix("op-")
        .is_some_and(|rest| rest.len() == 26 && rest.bytes().all(|b| ALPHABET.contains(&b)))
}

use crate::model::Error;

use super::constants::{MLLP_END_1, MLLP_END_2, MLLP_START};
use super::errors::MllpError;

/// Wrap a payload in MLLP framing (0x0B start, 0x1C 0x0D end).
pub fn wrap_mllp(bytes: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(bytes.len() + 3);
    buf.push(MLLP_START);
    buf.extend_from_slice(bytes);
    buf.push(MLLP_END_1);
    buf.push(MLLP_END_2);
    buf
}

/// Strip MLLP framing and return the payload; errors if the start byte or 0x1C 0x0D end sequence is missing.
pub fn unwrap_mllp(bytes: &[u8]) -> Result<&[u8], Error> {
    if bytes.is_empty() || bytes[0] != MLLP_START {
        return Err(Error::Framing(
            "Missing MLLP start block character (0x0B)".to_string(),
        ));
    }

    let end_pos = find_mllp_end(bytes)?;
    Ok(&bytes[1..end_pos])
}

/// Strip MLLP framing and return the payload, returning a typed MllpError if framing is missing.
pub fn unwrap_mllp_checked(bytes: &[u8]) -> Result<&[u8], MllpError> {
    if bytes.is_empty() || bytes[0] != MLLP_START {
        return Err(MllpError::MissingStartBlock);
    }

    let end_pos = find_mllp_end_checked(bytes)?;
    Ok(&bytes[1..end_pos])
}

/// Strip MLLP framing and return an owned copy of the payload.
pub fn unwrap_mllp_owned(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    unwrap_mllp(bytes).map(<[u8]>::to_vec)
}

/// Strip MLLP framing and return an owned payload, returning a typed MllpError if framing is missing.
pub fn unwrap_mllp_owned_checked(bytes: &[u8]) -> Result<Vec<u8>, MllpError> {
    unwrap_mllp_checked(bytes).map(<[u8]>::to_vec)
}

fn find_mllp_end(bytes: &[u8]) -> Result<usize, Error> {
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == MLLP_END_1 && bytes[i + 1] == MLLP_END_2 {
            return Ok(i);
        }
    }
    Err(Error::Framing(
        "Missing MLLP end block sequence (0x1C 0x0D)".to_string(),
    ))
}

fn find_mllp_end_checked(bytes: &[u8]) -> Result<usize, MllpError> {
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == MLLP_END_1 && bytes[i + 1] == MLLP_END_2 {
            return Ok(i);
        }
    }
    Err(MllpError::MissingEndBlock)
}

/// Return true if the bytes start with the MLLP start byte (0x0B); the end sequence is not checked.
pub fn is_mllp_framed(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes[0] == MLLP_START
}

/// Return the total framed length (including 0x0B and 0x1C 0x0D) of a complete MLLP message, or None if not framed or incomplete.
pub fn find_complete_mllp_message(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() || bytes[0] != MLLP_START {
        return None;
    }

    for i in 1..bytes.len().saturating_sub(1) {
        if bytes[i] == MLLP_END_1 && bytes[i + 1] == MLLP_END_2 {
            return Some(i + 2);
        }
    }

    None
}

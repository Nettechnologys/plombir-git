//! A limit on what a tar archive says about a member before its content.
//!
//! A long name, a long link target and the extended attributes come ahead of
//! the member they are for, as long as the archive makes them, and the `tar`
//! crate reads each into memory whole. A small part of an archive somebody
//! sent would so decide how much memory its reader takes.
//!
//! [`limited`] puts a reader under the archive that stops at a position, and
//! [`HeaderLimit::allow`] moves that position past each member in turn:
//!
//! ```ignore
//! let (reader, headers) = tar_headers::limited(reader, MOST, u64::MAX);
//! for entry in tar::Archive::new(reader).entries()? {
//!     let mut entry = entry?;
//!     headers.allow(&mut entry)?;
//! }
//! ```

use std::cell::Cell;
use std::io::{self, Read};
use std::rc::Rc;

/// A reader that stops where its [`HeaderLimit`] says.
pub struct Limited<R> {
    inner: R,
    limit: HeaderLimit,
}

/// How far a [`Limited`] reader goes.
#[derive(Clone)]
pub struct HeaderLimit {
    /// How much has been read.
    at: Rc<Cell<u64>>,
    /// Where the content of the last member ended.
    content_end: Rc<Cell<u64>>,
    most: u64,
    budget: u64,
}

/// `reader` for a [`tar::Archive`] that says at most `most` bytes about a member
/// before its content, and is read no further than `budget` bytes.
pub fn limited<R: Read>(reader: R, most: u64, budget: u64) -> (Limited<R>, HeaderLimit) {
    let limit = HeaderLimit {
        at: Rc::default(),
        content_end: Rc::default(),
        most,
        budget,
    };
    let reader = Limited {
        inner: reader,
        limit: limit.clone(),
    };
    (reader, limit)
}

impl HeaderLimit {
    /// Let the archive be read through `entry`, which it has just given out, and
    /// into the headers of the next. The answer is how much it said about this one.
    pub fn allow<R: Read>(&self, entry: &mut tar::Entry<'_, R>) -> io::Result<u64> {
        // A sparse file is larger than what the archive holds of it.
        let held = if entry.header().entry_type().is_gnu_sparse() {
            match said_ahead(entry)? {
                Some(size) => size,
                None => entry.header().entry_size()?,
            }
        } else {
            entry.size()
        };
        // An entry is given out when its headers are read and nothing of its
        // content is. Its own position leaves out the list of a sparse file.
        let content = self.at.get();
        let said = content.saturating_sub(self.content_end.get());
        self.content_end.set(content.saturating_add(held));
        Ok(said)
    }
}

/// The length that the attributes ahead of an entry give it, read as the
/// `tar` crate reads it: the first of several, and none where that is no number.
fn said_ahead<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<Option<u64>> {
    let Some(attributes) = entry.pax_extensions()? else {
        return Ok(None);
    };
    for attribute in attributes {
        let Ok(attribute) = attribute else { break };
        if attribute.key() == Ok("size") {
            let size = attribute.value().ok().and_then(|size| size.parse().ok());
            return Ok(size);
        }
    }
    Ok(None)
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let HeaderLimit {
            at,
            content_end,
            most,
            budget,
        } = &self.limit;
        let headers_end = content_end.get().saturating_add(*most);
        let left = headers_end.min(*budget).saturating_sub(at.get());
        if left == 0 && !buffer.is_empty() {
            return Err(io::Error::other(if at.get() >= *budget {
                format!("the archive unpacks to more than the {budget} bytes that are read of it")
            } else {
                format!("the archive says more than {most} bytes about a file before its content")
            }));
        }
        let most = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.inner.read(&mut buffer[..most])?;
        at.set(at.get() + read as u64);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an archive holds of a file with holes may be too long for its header,
    /// and is then said ahead of it.
    #[test]
    fn a_file_with_holes_may_say_its_length_ahead() {
        const HELD: u64 = 64 * 1024;
        let mut builder = tar::Builder::new(Vec::new());
        let length = HELD.to_string();
        builder
            .append_pax_extensions([("size", length.as_bytes())])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_path("holes").unwrap();
        header.set_size(0);
        let gnu = header.as_gnu_mut().unwrap();
        gnu.set_real_size(2 * HELD);
        gnu.sparse[0].set_offset(HELD);
        gnu.sparse[0].set_length(HELD);
        header.set_cksum();
        let mut archive = builder.into_inner().unwrap();
        archive.truncate(archive.len() - 1024);
        archive.extend(header.as_bytes());
        archive.resize(archive.len() + HELD as usize, b'x');
        archive.resize(archive.len() + 1024, 0);

        let (reader, headers) = limited(archive.as_slice(), 4096, u64::MAX);
        let mut read = Vec::new();
        for entry in tar::Archive::new(reader).entries().unwrap() {
            let mut entry = entry.unwrap();
            headers.allow(&mut entry).unwrap();
            entry.read_to_end(&mut read).unwrap();
        }
        assert_eq!(read.len() as u64, 2 * HELD);
        assert!(read.ends_with(&[b'x'; HELD as usize]));
    }
}

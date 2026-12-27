//! What the version of a document is made of.
//!
//! A count of revisions is not enough to guard a write. A document that is
//! deleted and made again counts from one again, so a writer that read the first
//! of its versions before the delete matches the new document and overwrites it.
//!
//! The number kept therefore says where in the write log the document was made
//! as well. [`seq`] adds the two up. Every revision takes a place in the log of
//! its own, so a document made later starts above every number that the one
//! before it had. Nothing has to be remembered about deleted documents, and a
//! replayed log gives the same numbers.
//!
//! A version from before this is a bare count. It reads as a document made at
//! the start of the log, whose two numbers are the same.

use crate::{LogOffset, Version};

/// Revisions are the low bits. A document that has more goes on counting from
/// two, and its [`seq`] goes on rising.
const REVISION_BITS: u32 = 24;
const MOST: u64 = (1 << REVISION_BITS) - 1;
/// Marks a precondition that is about [`seq`] and not about [`revision`].
const IS_SEQ: u64 = 1 << 63;

/// The version of a document made by the write at `offset`.
pub fn first(offset: LogOffset) -> Version {
    offset.min((IS_SEQ >> REVISION_BITS) - 1) << REVISION_BITS | 1
}

/// The version after `version`.
pub fn next(version: Version) -> Version {
    if version & MOST == MOST {
        // Not from one, which would say that the document is new.
        return ((version >> REVISION_BITS) + MOST - 1) << REVISION_BITS | 2;
    }
    version + 1
}

/// How many times the document has been written.
pub fn revision(version: Version) -> u64 {
    version & MOST
}

/// A number that no other state of any document with this id has.
pub fn seq(version: Version) -> u64 {
    (version >> REVISION_BITS) + (version & MOST)
}

/// The precondition that a document is at `seq`.
pub fn if_seq(seq: u64) -> Version {
    seq.min(IS_SEQ - 1) | IS_SEQ
}

/// Whether a document at `have`, which is 0 for none, is what `want` asks for.
/// If not, the number that was wanted and the one there is.
pub fn check(want: Version, have: Version) -> Result<(), (u64, u64)> {
    let (want, have) = if want & IS_SEQ != 0 {
        (want ^ IS_SEQ, seq(have))
    } else {
        (want, revision(have))
    };
    if want == have {
        Ok(())
    } else {
        Err((want, have))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_made_again_is_past_the_one_before() {
        // Made at 5, written at 6 and 7, deleted at 8, made again at 9.
        let old = next(next(first(5)));
        let new = first(9);
        assert_eq!((revision(old), revision(new)), (3, 1));
        assert!(seq(new) > seq(old));
        assert_eq!(check(if_seq(seq(old)), new), Err((8, 10)));
        assert_eq!(check(if_seq(seq(old)), old), Ok(()));
        assert_eq!(check(3, old), Ok(()));
        assert_eq!(check(if_seq(u64::MAX), old), Err((IS_SEQ - 1, 8)));
    }

    #[test]
    fn a_bare_count_goes_on_as_it_was() {
        assert_eq!((revision(7), seq(7), next(7)), (7, 7, 8));
        assert_eq!(check(7, 7), Ok(()));
        assert_eq!(check(if_seq(7), 7), Ok(()));
        assert_eq!(check(7, 0), Err((7, 0)));
    }

    #[test]
    fn the_sequence_rises_past_the_last_revision_there_is_room_for() {
        let last = first(5) + MOST - 1;
        assert_eq!(seq(next(last)), seq(last) + 1);
        assert_eq!(revision(next(last)), 2);
        assert!(check(if_seq(9), first(u64::MAX)).is_err());
        assert_eq!(first(u64::MAX) & IS_SEQ, 0);
    }
}

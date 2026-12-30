use super::{LEVEL, TABLE_LOG};
use std::cell::RefCell;
use zstd::dict::{DecoderDictionary, EncoderDictionary};
use zstd::zstd_safe::{CCtx, CParameter, DCtx};

/// Shared by the packers of all threads.
pub(crate) struct PackDict(EncoderDictionary<'static>);

impl PackDict {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        Self(EncoderDictionary::copy(bytes, LEVEL))
    }
}

pub(crate) struct Packer<'a> {
    context: CCtx<'static>,
    dict: Option<&'a PackDict>,
}

impl<'a> Packer<'a> {
    pub(crate) fn new(dict: Option<&'a PackDict>) -> Self {
        let mut context = CCtx::create();
        let _ = context.set_parameter(CParameter::CompressionLevel(LEVEL));
        let _ = context.set_parameter(CParameter::WindowLog(TABLE_LOG));
        let _ = context.set_parameter(CParameter::HashLog(TABLE_LOG));
        let _ = context.set_parameter(CParameter::ChainLog(TABLE_LOG));
        Self { context, dict }
    }

    /// For parts of a file. Higher levels take much longer than copying it.
    pub(crate) fn for_frames() -> Self {
        let mut context = CCtx::create();
        let _ = context.set_parameter(CParameter::CompressionLevel(3));
        Self { context, dict: None }
    }

    /// Replaces what is in `out`, which has room for `compress_bound(raw.len())`.
    pub(crate) fn pack(&mut self, raw: &[u8], out: &mut Vec<u8>) -> bool {
        match self.dict {
            Some(dict) => self.context.compress_using_cdict(out, raw, dict.0.as_cdict()),
            None => self.context.compress2(out, raw),
        }
        .is_ok()
    }
}

pub(crate) struct UnpackDict(DecoderDictionary<'static>);

impl UnpackDict {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        Self(DecoderDictionary::copy(bytes))
    }
}

/// What blocks are unpacked into.
pub(crate) type Buffer = Vec<u8>;

/// Puts bytes that are unpacked already into a buffer.
#[cfg(not(bun_zstd))]
pub(crate) fn fill(out: &mut Buffer, raw: &[u8]) -> bool {
    out.clear();
    if out.try_reserve(raw.len()).is_err() {
        return false;
    }
    out.extend_from_slice(raw);
    true
}

/// For an empty buffer. Fails when there is no memory for it.
#[cfg(not(bun_zstd))]
pub(crate) fn make_room(out: &mut Buffer, room: usize) -> bool {
    out.try_reserve(room).is_ok()
}

/// Replaces what is in `out` and writes no more than its capacity.
pub(crate) fn unpack(packed: &[u8], dict: Option<&UnpackDict>, out: &mut Buffer) -> bool {
    thread_local! {
        static CONTEXT: RefCell<DCtx<'static>> = RefCell::new(DCtx::create());
    }
    CONTEXT.with_borrow_mut(|context| {
        match dict {
            Some(dict) => context.decompress_using_ddict(out, packed, dict.0.as_ddict()),
            None => context.decompress(out, packed),
        }
        .is_ok()
    })
}

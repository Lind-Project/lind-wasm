//! Image classification for Lind-IF `belongs_to_runtime`, from the file
//! header only.

use std::io::Read;

/// The executable format of an image file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageKind {
    /// A Wasm module (`\0asm`).
    Wasm,
    /// A precompiled Wasm module (ELF relocatable).
    CWasm,
    /// An interpreter script (`#!`).
    Script,
    /// A position-independent ELF image (shared object or PIE).
    ElfDyn,
    /// Not readable or not a known format.
    Unknown,
}

const ET_REL: u16 = 1;
const ET_DYN: u16 = 3;

pub(crate) fn classify(path: &str) -> ImageKind {
    let mut header = [0u8; 18];
    let length = match std::fs::File::open(path).and_then(|mut file| {
        let mut length = 0;
        while length < header.len() {
            match file.read(&mut header[length..])? {
                0 => break,
                read => length += read,
            }
        }
        Ok(length)
    }) {
        Ok(length) => length,
        Err(_) => return ImageKind::Unknown,
    };
    classify_header(&header[..length])
}

fn classify_header(header: &[u8]) -> ImageKind {
    if header.starts_with(b"\0asm") {
        return ImageKind::Wasm;
    }
    if header.starts_with(b"#!") {
        return ImageKind::Script;
    }
    if header.len() >= 18 && header.starts_with(b"\x7fELF") {
        // e_type follows the 16-byte e_ident; EI_DATA selects its byte order.
        let e_type = match header[5] {
            1 => u16::from_le_bytes([header[16], header[17]]),
            2 => u16::from_be_bytes([header[16], header[17]]),
            _ => return ImageKind::Unknown,
        };
        return match e_type {
            ET_REL => ImageKind::CWasm,
            ET_DYN => ImageKind::ElfDyn,
            _ => ImageKind::Unknown,
        };
    }
    ImageKind::Unknown
}

/// Whether `path` names an LFI image (by its `.lfi` extension).
pub(crate) fn has_lfi_extension(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "lfi")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf(e_type: u16) -> Vec<u8> {
        let mut header = b"\x7fELF\x02\x01\x01".to_vec();
        header.resize(16, 0);
        header.extend_from_slice(&e_type.to_le_bytes());
        header
    }

    #[test]
    fn classifies_headers() {
        assert_eq!(classify_header(b"\0asm\x01\0\0\0"), ImageKind::Wasm);
        assert_eq!(classify_header(b"#!/bin/sh\n"), ImageKind::Script);
        assert_eq!(classify_header(&elf(ET_REL)), ImageKind::CWasm);
        assert_eq!(classify_header(&elf(ET_DYN)), ImageKind::ElfDyn);
        assert_eq!(classify_header(&elf(2)), ImageKind::Unknown);
        assert_eq!(classify_header(&elf(ET_DYN)[..17]), ImageKind::Unknown);
        assert_eq!(classify_header(b""), ImageKind::Unknown);
    }

    #[test]
    fn unreadable_files_are_unknown() {
        assert_eq!(classify("/nonexistent/lind/image"), ImageKind::Unknown);
        assert!(has_lfi_extension("/bin/prog.lfi"));
        assert!(!has_lfi_extension("/bin/prog.so"));
    }
}

//! where cpython's runtime is in a 64-bit ELF image, read a header at a time
//!
//! linux's alone, and built everywhere under test so the parse is checked on
//! every machine that runs the tests rather than only on linux ones

/// the ELF section cpython puts `_PyRuntime` in
const SECTION: &[u8] = b".PyRuntime";

/// how long a section-name table is read at most. cpython's is a few hundred
/// bytes, and one longer than this is not an image to trust a length from
const NAMES_AT_MOST: usize = 1 << 20;

/// `.PyRuntime`'s `sh_addr`, and the image's load address, in a 64-bit ELF
///
/// `read(offset, length)` is the image's bytes there, or `None` when the image
/// has none. only the headers and the section names are read
pub(crate) fn section_of(read: impl Fn(u64, usize) -> Option<Vec<u8>>) -> Option<(u64, u64)> {
    let header = read(0, 64)?;
    if header.get(..4)? != b"\x7fELF" || *header.get(4)? != 2 {
        return None;
    }
    let index = |value: u64| usize::try_from(value).ok();

    let program_headers = long(&header, 0x20)?;
    let section_headers = long(&header, 0x28)?;
    let program_size = index(half(&header, 0x36)?)?;
    let program_count = index(half(&header, 0x38)?)?;
    let section_size = index(half(&header, 0x3a)?)?;
    let section_count = index(half(&header, 0x3c)?)?;
    let names_index = index(half(&header, 0x3e)?)?;
    if section_size < 64 || program_size < 56 || names_index >= section_count {
        return None;
    }

    let sections = read(section_headers, section_count.checked_mul(section_size)?)?;
    let section = |at: usize| sections.get(at * section_size..(at + 1) * section_size);
    let names_entry = section(names_index)?;
    let names_size = index(long(names_entry, 32)?)?;
    if names_size > NAMES_AT_MOST {
        return None;
    }
    let names = read(long(names_entry, 24)?, names_size)?;

    let mut address = None;
    for at in 0..section_count {
        let entry = section(at)?;
        let name = names.get(index(word(entry, 0)?)?..)?;
        let end = name.iter().position(|byte| *byte == 0)?;
        if &name[..end] == SECTION {
            address = Some(long(entry, 16)?);
            break;
        }
    }
    let address = address?;

    let programs = read(program_headers, program_count.checked_mul(program_size)?)?;
    for at in 0..program_count {
        let entry = programs.get(at * program_size..(at + 1) * program_size)?;
        // `PT_LOAD`
        if word(entry, 0)? == 1 {
            let vaddr = long(entry, 16)?;
            let align = long(entry, 48)?.max(1);
            return Some((address, vaddr - vaddr % align));
        }
    }
    None
}

fn half(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from(u16::from_ne_bytes(
        bytes.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn word(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from(u32::from_ne_bytes(
        bytes.get(at..at + 4)?.try_into().ok()?,
    )))
}

fn long(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::section_of;

    /// an ELF with two `PT_LOAD`s and three sections — the null one, the
    /// names, and `named` — laid out the way a linker lays one out: headers,
    /// then names, then section headers at the end
    fn image(named: &[u8], first_load: u64, align: u64) -> Vec<u8> {
        let mut names = b"\0.shstrtab\0".to_vec();
        let named_at = names.len();
        names.extend_from_slice(named);
        names.push(0);
        let programs_at = 64_usize;
        let names_at = programs_at + 2 * 56;
        let sections_at = names_at + names.len();
        let mut bytes = vec![0_u8; sections_at + 3 * 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        let put = |bytes: &mut Vec<u8>, at: usize, value: &[u8]| {
            bytes[at..at + value.len()].copy_from_slice(value);
        };
        put(&mut bytes, 0x20, &(programs_at as u64).to_ne_bytes());
        put(&mut bytes, 0x28, &(sections_at as u64).to_ne_bytes());
        put(&mut bytes, 0x36, &56_u16.to_ne_bytes());
        put(&mut bytes, 0x38, &2_u16.to_ne_bytes());
        put(&mut bytes, 0x3a, &64_u16.to_ne_bytes());
        put(&mut bytes, 0x3c, &3_u16.to_ne_bytes());
        put(&mut bytes, 0x3e, &1_u16.to_ne_bytes());
        for (at, vaddr) in [(0, first_load), (1, first_load + 0x10_0000)] {
            let entry = programs_at + at * 56;
            put(&mut bytes, entry, &1_u32.to_ne_bytes());
            put(&mut bytes, entry + 16, &vaddr.to_ne_bytes());
            put(&mut bytes, entry + 48, &align.to_ne_bytes());
        }
        put(&mut bytes, names_at, &names);
        let names_entry = sections_at + 64;
        put(&mut bytes, names_entry, &1_u32.to_ne_bytes());
        put(
            &mut bytes,
            names_entry + 24,
            &(names_at as u64).to_ne_bytes(),
        );
        put(
            &mut bytes,
            names_entry + 32,
            &(names.len() as u64).to_ne_bytes(),
        );
        let named_entry = sections_at + 128;
        put(
            &mut bytes,
            named_entry,
            &u32::try_from(named_at)
                .expect("the names are a few bytes")
                .to_ne_bytes(),
        );
        put(&mut bytes, named_entry + 16, &0x54_05b8_u64.to_ne_bytes());
        bytes
    }

    fn reading(bytes: &[u8]) -> impl Fn(u64, usize) -> Option<Vec<u8>> + '_ {
        |offset, length| {
            let start = usize::try_from(offset).ok()?;
            bytes
                .get(start..start.checked_add(length)?)
                .map(<[u8]>::to_vec)
        }
    }

    #[test]
    fn the_runtime_section_is_found_with_the_first_load_rounded_to_its_alignment() {
        let bytes = image(b".PyRuntime", 0x40_1234, 0x1000);
        assert_eq!(section_of(reading(&bytes)), Some((0x54_05b8, 0x40_1000)));
    }

    #[test]
    fn an_image_without_the_section_has_no_runtime() {
        let bytes = image(b".PyRuntimeX", 0, 0x1_0000);
        assert_eq!(section_of(reading(&bytes)), None);
        let bytes = image(b".data", 0, 0x1_0000);
        assert_eq!(section_of(reading(&bytes)), None);
    }

    #[test]
    fn a_truncated_image_has_no_runtime_rather_than_a_wrong_one() {
        let bytes = image(b".PyRuntime", 0, 0x1_0000);
        for length in [0, 4, 63, 64, bytes.len() - 1] {
            assert_eq!(
                section_of(reading(&bytes[..length])),
                None,
                "cut to {length} bytes"
            );
        }
    }

    #[test]
    fn what_is_not_a_64_bit_elf_has_no_runtime() {
        let mut bytes = image(b".PyRuntime", 0, 0x1_0000);
        bytes[4] = 1;
        assert_eq!(section_of(reading(&bytes)), None);
        bytes[4] = 2;
        bytes[0] = 0;
        assert_eq!(section_of(reading(&bytes)), None);
    }
}

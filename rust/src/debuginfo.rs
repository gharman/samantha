//! The program's statics and their types, from its own debug information.
//!
//! Rust has no reflection at run time. A build with debug information does describe
//! every `static`: its name, its address, and the layout of its type. This module
//! reads that description for the project's own crates and nothing else.
//!
//! Linux: the DWARF is in the executable. macOS: it is in the object files that the
//! executable's symbol table names, unless `dsymutil` or strip removed them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use gimli::{AttributeValue, DebugInfoOffset, UnitOffset};
use object::{Object, ObjectSection, ObjectSymbol};

type Slice<'a> = gimli::EndianSlice<'a, gimli::RunTimeEndian>;
type Unit<'a, 'u> = gimli::UnitRef<'u, Slice<'a>>;
type Entry<'a, 'e, 'u> = gimli::DebuggingInformationEntry<'e, 'u, Slice<'a>>;

/// An index into `DebugInfo::types`.
pub(crate) type TypeId = usize;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Type {
    Base {
        name: String,
        size: u64,
        encoding: Encoding,
    },
    /// A struct, a tuple, a union, or an enum with data (then `variants` is set).
    Struct {
        name: String,
        size: u64,
        fields: Vec<Field>,
        variants: Option<Variants>,
        params: Vec<(String, TypeId)>,
        is_union: bool,
    },
    /// An enum without data.
    Choice {
        name: String,
        size: u64,
        choices: Vec<(String, i128)>,
    },
    Pointer {
        name: String,
        target: TypeId,
    },
    Array {
        element: TypeId,
        count: u64,
    },
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    Bool,
    Char,
    Float,
    Signed,
    Unsigned,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Field {
    pub name: String,
    pub offset: u64,
    pub ty: TypeId,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Variants {
    /// Where the discriminant is, and its type. None: there is one variant only.
    pub tag: Option<(u64, TypeId)>,
    /// (discriminant, variant). None: the variant for every other discriminant.
    pub cases: Vec<(Option<i128>, Field)>,
}

/// One `static` of the project.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Static {
    /// `crate::module::NAME`
    pub path: String,
    pub address: u64,
    pub ty: TypeId,
    /// The static is in writable memory. The compiler puts an atomic that the program
    /// never changes in read-only memory, or removes it.
    pub writable: bool,
}

#[derive(Debug, Default)]
pub(crate) struct DebugInfo {
    pub types: Vec<Type>,
    pub statics: Vec<Static>,
    /// The project's crates, by name.
    pub crates: Vec<String>,
}

/// Why there is no live map.
pub(crate) const NO_DEBUG_INFO: &str = "no debug information for this project in the program";

impl DebugInfo {
    /// Read the running program. `root` is the project root.
    pub(crate) fn of_this_program(root: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(executable()?).map_err(|error| error.to_string())?;
        let map = Map::new(&file)?;
        let mut found = Self::read(map.bytes(), root)?;
        if found.statics.is_empty() && found.crates.is_empty() {
            return Err(NO_DEBUG_INFO.into());
        }
        let bias = load_bias();
        for item in &mut found.statics {
            item.address = item.address.wrapping_add(bias);
        }
        Ok(found)
    }

    /// Read an executable. The addresses are those of the file, without a load bias.
    pub(crate) fn read(bytes: &[u8], root: &Path) -> Result<Self, String> {
        let program = object::File::parse(bytes).map_err(|error| error.to_string())?;
        let symbols = Symbols::new(&program);
        let mut builder = Builder::new(root);
        if program.format() == object::BinaryFormat::MachO {
            for (path, members) in object_files(&program) {
                // A missing file (a cleaned build) only makes the map smaller.
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                let mut read = |bytes: &[u8]| match object::File::parse(bytes) {
                    Ok(object) => builder.object(&object, &symbols, true),
                    Err(_) => Ok(()),
                };
                if members.is_empty() {
                    read(&bytes)?;
                    continue;
                }
                let Ok(archive) = object::read::archive::ArchiveFile::parse(&*bytes) else {
                    continue;
                };
                for member in archive.members().flatten() {
                    if members.iter().any(|name| name == member.name()) {
                        if let Ok(data) = member.data(&*bytes) {
                            read(data)?;
                        }
                    }
                }
            }
        } else {
            builder.object(&program, &symbols, false)?;
        }
        Ok(builder.finish())
    }

    pub(crate) fn name(&self, ty: TypeId) -> String {
        match &self.types[ty] {
            Type::Base { name, .. }
            | Type::Struct { name, .. }
            | Type::Choice { name, .. }
            | Type::Pointer { name, .. } => name.clone(),
            Type::Array { element, count } => format!("[{}; {count}]", self.name(*element)),
            Type::Unknown => "?".into(),
        }
    }
}

fn executable() -> Result<PathBuf, String> {
    if cfg!(target_os = "linux") {
        // This opens the file that runs, also when a new build replaced it on disk.
        return Ok("/proc/self/exe".into());
    }
    std::env::current_exe().map_err(|error| error.to_string())
}

/// A file mapped read-only: debug information can be hundreds of megabytes.
struct Map {
    address: *mut libc::c_void,
    length: usize,
}

impl Map {
    fn new(file: &std::fs::File) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        let length = file.metadata().map_err(|error| error.to_string())?.len() as usize;
        // SAFETY: a new private mapping of an open file; it is checked below.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Self { address, length })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping lives as long as self. The file of a running program does
        // not change: the system refuses a write to it, and a build replaces it.
        unsafe { std::slice::from_raw_parts(self.address.cast(), self.length) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the same range that mmap returned.
        unsafe { libc::munmap(self.address, self.length) };
    }
}

/// How far the program is from the addresses in its file.
#[cfg(target_os = "linux")]
fn load_bias() -> u64 {
    unsafe extern "C" fn first(
        info: *mut libc::dl_phdr_info,
        _: libc::size_t,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        // The first object is the program itself.
        #[allow(clippy::useless_conversion)] // u32 on a 32-bit system
        let base = u64::try_from((*info).dlpi_addr).unwrap_or(0);
        *data.cast::<u64>() = base;
        1
    }
    let mut bias = 0u64;
    // SAFETY: the callback writes one u64 through the pointer that it gets here.
    unsafe { libc::dl_iterate_phdr(Some(first), (&mut bias as *mut u64).cast()) };
    bias
}

#[cfg(target_os = "macos")]
fn load_bias() -> u64 {
    extern "C" {
        fn _dyld_get_image_vmaddr_slide(index: u32) -> isize;
    }
    // SAFETY: image 0 is the program itself.
    unsafe { _dyld_get_image_vmaddr_slide(0) as u64 }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn load_bias() -> u64 {
    0
}

/// The files with the DWARF of a macOS program: object files, and libraries with the
/// names of their members.
fn object_files(program: &object::File) -> BTreeMap<PathBuf, Vec<Vec<u8>>> {
    let mut found: BTreeMap<PathBuf, Vec<Vec<u8>>> = BTreeMap::new();
    for file in program.object_map().objects() {
        let path = PathBuf::from(String::from_utf8_lossy(file.path()).into_owned());
        if path.components().any(|part| part.as_os_str() == "rustlib") {
            continue; // the standard library
        }
        let members = found.entry(path).or_default();
        members.extend(file.member().map(<[u8]>::to_vec));
    }
    found
}

/// Addresses of the linked program: by symbol name, and which memory is writable.
struct Symbols {
    by_name: HashMap<String, u64>,
    writable: Vec<std::ops::Range<u64>>,
}

impl Symbols {
    fn new(program: &object::File) -> Self {
        let mangled = |name: &str| name.contains("_R") || name.contains("_ZN");
        let by_name = program
            .symbols()
            .filter(|symbol| symbol.is_definition() && symbol.kind() != object::SymbolKind::Text)
            .filter_map(|symbol| Some((symbol.name().ok()?, symbol.address())))
            .filter(|(name, _)| mangled(name))
            .map(|(name, address)| (name.to_string(), address))
            .collect();
        let writable = program
            .sections()
            .filter(|section| match section.flags() {
                object::SectionFlags::Elf { sh_flags } => {
                    let relocated_then_read_only = section
                        .name()
                        .is_ok_and(|name| name.starts_with(".data.rel.ro"));
                    sh_flags & u64::from(object::elf::SHF_WRITE) != 0 && !relocated_then_read_only
                }
                _ => section
                    .segment_name()
                    .is_ok_and(|name| name == Some("__DATA")),
            })
            .map(|section| section.address()..section.address() + section.size())
            .collect();
        Self { by_name, writable }
    }
}

/// Where a type is described: object file and offset in its `.debug_info`.
type Key = (usize, usize);

struct Builder<'r> {
    root: &'r Path,
    info: DebugInfo,
    ids: HashMap<Key, TypeId>,
    file: usize,
    seen: HashMap<String, u64>,
}

impl<'r> Builder<'r> {
    fn new(root: &'r Path) -> Self {
        Self {
            root,
            info: DebugInfo::default(),
            ids: HashMap::new(),
            file: 0,
            seen: HashMap::new(),
        }
    }

    fn finish(mut self) -> DebugInfo {
        self.info.statics.sort_by(|a, b| a.path.cmp(&b.path));
        self.info.crates.sort();
        self.info.crates.dedup();
        self.info
    }

    /// Read the project's units of one object. `by_symbol`: the object is not linked,
    /// so its addresses mean nothing and the program's symbols give them.
    fn object(
        &mut self,
        object: &object::File,
        symbols: &Symbols,
        by_symbol: bool,
    ) -> Result<(), String> {
        self.file += 1;
        let endian = if object.is_little_endian() {
            gimli::RunTimeEndian::Little
        } else {
            gimli::RunTimeEndian::Big
        };
        let load = |id: gimli::SectionId| -> Result<Slice, gimli::Error> {
            let data = object
                .section_by_name(id.name())
                .and_then(|section| section.data().ok())
                .unwrap_or(&[]);
            Ok(gimli::EndianSlice::new(data, endian))
        };
        let dwarf = gimli::Dwarf::load(load).map_err(|error| error.to_string())?;
        // Types that the project's units use from other units (link-time optimization).
        let mut elsewhere: Vec<usize> = Vec::new();
        let mut units = dwarf.units();
        while let Ok(Some(header)) = units.next() {
            let Ok(unit) = dwarf.unit(header) else {
                continue;
            };
            if self.of_project(&unit) {
                let unit = unit.unit_ref(&dwarf);
                self.unit(unit, Some((symbols, by_symbol)), &mut elsewhere)
                    .map_err(|error| error.to_string())?;
            }
        }
        for _ in 0..4 {
            elsewhere.retain(|offset| {
                self.ids
                    .get(&(self.file, *offset))
                    .is_some_and(|id| self.info.types[*id] == Type::Unknown)
            });
            if elsewhere.is_empty() {
                break;
            }
            let wanted = std::mem::take(&mut elsewhere);
            let mut units = dwarf.units();
            while let Ok(Some(header)) = units.next() {
                let start = header.offset().as_debug_info_offset().map_or(0, |o| o.0);
                let range = start..start + header.length_including_self();
                if wanted.iter().any(|offset| range.contains(offset)) {
                    let Ok(unit) = dwarf.unit(header) else {
                        continue;
                    };
                    self.unit(unit.unit_ref(&dwarf), None, &mut elsewhere)
                        .map_err(|error| error.to_string())?;
                }
            }
        }
        Ok(())
    }

    /// Units say in which folder the compiler ran and which file it compiled.
    fn of_project(&self, unit: &gimli::Unit<Slice>) -> bool {
        let folder = unit
            .comp_dir
            .map(|text| text.to_string_lossy().into_owned());
        let name = unit.name.map(|text| text.to_string_lossy().into_owned());
        let Some(name) = name else { return false };
        let file = name.split("/@/").next().unwrap_or_default();
        self.contains(&Path::new(folder.as_deref().unwrap_or("")).join(file))
    }

    fn contains(&self, file: &Path) -> bool {
        // Samantha's own crate can be inside the project; she does not change herself.
        let own = Path::new(env!("CARGO_MANIFEST_DIR")).join(if cfg!(test) { "-" } else { "src" });
        file.strip_prefix(self.root)
            .is_ok_and(|rest| !rest.starts_with("target") && !rest.starts_with("vendor"))
            && !file.starts_with(own)
    }

    fn id(&mut self, offset: usize) -> TypeId {
        *self.ids.entry((self.file, offset)).or_insert_with(|| {
            self.info.types.push(Type::Unknown);
            self.info.types.len() - 1
        })
    }

    /// The type that an entry refers to.
    fn type_of<'a>(
        &mut self,
        unit: Unit<'a, '_>,
        entry: &Entry<'a, '_, '_>,
        name: gimli::DwAt,
        elsewhere: &mut Vec<usize>,
    ) -> Result<TypeId, gimli::Error> {
        let offset = match entry.attr_value(name)? {
            Some(AttributeValue::UnitRef(offset)) => global(&unit, offset),
            Some(AttributeValue::DebugInfoRef(DebugInfoOffset(offset))) => {
                elsewhere.push(offset);
                offset
            }
            _ => usize::MAX, // the unit type `()` of a pointer, or a form of the future
        };
        Ok(self.id(offset))
    }

    fn unit(
        &mut self,
        unit: Unit,
        statics: Option<(&Symbols, bool)>,
        elsewhere: &mut Vec<usize>,
    ) -> Result<(), gimli::Error> {
        // The names of the entries that enclose the current one, by depth.
        let mut scopes: Vec<(isize, String)> = Vec::new();
        // The struct, enum, or array whose members follow, by depth.
        let mut open: Vec<(isize, TypeId)> = Vec::new();
        // The variant whose member follows: (depth, discriminant).
        let mut case: Option<(isize, Option<i128>)> = None;
        let mut tag_member: Option<usize> = None;
        let mut depth = 0isize;
        let mut entries = unit.entries();
        while let Some((delta, entry)) = entries.next_dfs()? {
            depth += delta;
            scopes.retain(|(at, _)| *at < depth);
            open.retain(|(at, _)| *at < depth);
            if case.is_some_and(|(at, _)| at >= depth) {
                case = None;
            }
            let name = attr_text(&unit, entry, gimli::DW_AT_name)?;
            let here = global(&unit, entry.offset());
            let qualified = |name: &str| {
                let parts = scopes.iter().map(|(_, name)| name.as_str());
                parts.chain([name]).collect::<Vec<_>>().join("::")
            };
            match entry.tag() {
                gimli::DW_TAG_namespace => {
                    scopes.push((depth, name.unwrap_or_default()));
                }
                gimli::DW_TAG_subprogram => {
                    let name = name.unwrap_or_default();
                    if statics.is_some() {
                        self.note_crate(&unit, entry, scopes.first())?;
                    }
                    scopes.push((depth, name));
                }
                gimli::DW_TAG_base_type => {
                    let id = self.id(here);
                    self.info.types[id] = Type::Base {
                        name: name.unwrap_or_default(),
                        size: size_of(entry)?,
                        encoding: encoding(entry)?,
                    };
                }
                gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type => {
                    let id = self.id(here);
                    let name = name.unwrap_or_default();
                    // Primitive-like names (`&str`, `(i32, bool)`) have no path.
                    self.info.types[id] = Type::Struct {
                        name: qualified(&name),
                        size: size_of(entry)?,
                        fields: Vec::new(),
                        variants: None,
                        params: Vec::new(),
                        is_union: entry.tag() == gimli::DW_TAG_union_type,
                    };
                    open.push((depth, id));
                    scopes.push((depth, name));
                }
                gimli::DW_TAG_enumeration_type => {
                    let id = self.id(here);
                    self.info.types[id] = Type::Choice {
                        name: qualified(&name.unwrap_or_default()),
                        size: size_of(entry)?,
                        choices: Vec::new(),
                    };
                    open.push((depth, id));
                }
                gimli::DW_TAG_enumerator => {
                    let value = constant(entry, gimli::DW_AT_const_value)?;
                    let top = open.last().map(|(_, id)| *id);
                    if let (Some(id), Some(value)) = (top, value) {
                        if let Type::Choice { choices, .. } = &mut self.info.types[id] {
                            choices.push((name.unwrap_or_default(), value));
                        }
                    }
                }
                gimli::DW_TAG_pointer_type => {
                    let target = self.type_of(unit, entry, gimli::DW_AT_type, elsewhere)?;
                    let id = self.id(here);
                    self.info.types[id] = Type::Pointer {
                        name: name.unwrap_or_else(|| "*".into()),
                        target,
                    };
                }
                gimli::DW_TAG_array_type => {
                    let element = self.type_of(unit, entry, gimli::DW_AT_type, elsewhere)?;
                    let id = self.id(here);
                    self.info.types[id] = Type::Array { element, count: 0 };
                    open.push((depth, id));
                }
                gimli::DW_TAG_subrange_type => {
                    let count = constant(entry, gimli::DW_AT_count)?;
                    let top = open.last().map(|(_, id)| *id);
                    if let (Some(id), Some(found)) = (top, count) {
                        if let Type::Array { count, .. } = &mut self.info.types[id] {
                            *count = found.max(0) as u64;
                        }
                    }
                }
                gimli::DW_TAG_template_type_parameter => {
                    let ty = self.type_of(unit, entry, gimli::DW_AT_type, elsewhere)?;
                    let top = open.last().filter(|(at, _)| *at == depth - 1);
                    if let Some((_, id)) = top {
                        if let Type::Struct { params, .. } = &mut self.info.types[*id] {
                            params.push((name.unwrap_or_default(), ty));
                        }
                    }
                }
                gimli::DW_TAG_variant_part => {
                    tag_member = match entry.attr_value(gimli::DW_AT_discr)? {
                        Some(AttributeValue::UnitRef(offset)) => Some(global(&unit, offset)),
                        _ => None,
                    };
                    let top = open.last().map(|(_, id)| *id);
                    if let Some(id) = top {
                        if let Type::Struct { variants, .. } = &mut self.info.types[id] {
                            *variants = Some(Variants {
                                tag: None,
                                cases: Vec::new(),
                            });
                        }
                    }
                }
                gimli::DW_TAG_variant => {
                    case = Some((depth, constant(entry, gimli::DW_AT_discr_value)?));
                }
                gimli::DW_TAG_member => {
                    let ty = self.type_of(unit, entry, gimli::DW_AT_type, elsewhere)?;
                    let offset = constant(entry, gimli::DW_AT_data_member_location)?;
                    let field = Field {
                        name: name.unwrap_or_default(),
                        offset: offset.unwrap_or(0).max(0) as u64,
                        ty,
                    };
                    let is_tag = tag_member == Some(here);
                    let top = open.last().map(|(_, id)| *id);
                    let Some(id) = top else { continue };
                    if let Type::Struct {
                        fields, variants, ..
                    } = &mut self.info.types[id]
                    {
                        match (variants, case) {
                            (Some(variants), _) if is_tag => {
                                variants.tag = Some((field.offset, ty));
                            }
                            (Some(variants), Some((_, value))) => {
                                variants.cases.push((value, field));
                            }
                            _ => fields.push(field),
                        }
                    }
                }
                gimli::DW_TAG_variable => {
                    let Some((symbols, by_symbol)) = statics else {
                        continue;
                    };
                    self.variable(
                        unit,
                        entry,
                        name.map(|name| qualified(&name)),
                        (symbols, by_symbol),
                        scopes.first(),
                        elsewhere,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// A function or a static in a file of the project names one of its crates.
    fn note_crate<'a>(
        &mut self,
        unit: &Unit<'a, '_>,
        entry: &Entry<'a, '_, '_>,
        scope: Option<&(isize, String)>,
    ) -> Result<bool, gimli::Error> {
        let inside = declared_in(unit, entry)?.is_some_and(|file| self.contains(&file));
        if let (true, Some((_, name))) = (inside, scope) {
            if !self.info.crates.contains(name) {
                self.info.crates.push(name.clone());
            }
        }
        Ok(inside)
    }

    fn variable<'a>(
        &mut self,
        unit: Unit<'a, '_>,
        entry: &Entry<'a, '_, '_>,
        path: Option<String>,
        (symbols, by_symbol): (&Symbols, bool),
        scope: Option<&(isize, String)>,
        elsewhere: &mut Vec<usize>,
    ) -> Result<(), gimli::Error> {
        let Some(path) = path else { return Ok(()) };
        // Exactly one fixed address: not a local, a thread-local, or a static that the
        // optimizer split in pieces.
        let Some(AttributeValue::Exprloc(expression)) = entry.attr_value(gimli::DW_AT_location)?
        else {
            return Ok(());
        };
        let mut operations = expression.operations(unit.encoding());
        let address = match (operations.next()?, operations.next()?) {
            (Some(gimli::Operation::Address { address }), None) => address,
            (Some(gimli::Operation::AddressIndex { index }), None) => unit.address(index)?,
            _ => return Ok(()),
        };
        if !self.note_crate(&unit, entry, scope)? {
            return Ok(());
        }
        let linkage = attr_text(&unit, entry, gimli::DW_AT_linkage_name)?;
        let symbol = linkage.and_then(|name| {
            let names = [name.clone(), format!("_{name}")];
            names
                .iter()
                .find_map(|name| symbols.by_name.get(name).copied())
        });
        let address = match (by_symbol, symbol) {
            (true, Some(symbol)) => symbol,
            (true, None) => return Ok(()), // the linker removed it
            // The two sources must agree. A stripped program has no symbols.
            (false, Some(symbol)) if symbol != address => return Ok(()),
            (false, _) => address,
        };
        if address == 0 || self.seen.insert(path.clone(), address).is_some() {
            return Ok(());
        }
        let ty = self.type_of(unit, entry, gimli::DW_AT_type, elsewhere)?;
        self.info.statics.push(Static {
            path,
            address,
            ty,
            writable: symbols
                .writable
                .iter()
                .any(|range| range.contains(&address)),
        });
        Ok(())
    }
}

fn global(unit: &Unit, offset: UnitOffset) -> usize {
    offset
        .to_debug_info_offset(&unit.header)
        .map_or(usize::MAX, |offset| offset.0)
}

fn attr_text<'a>(
    unit: &Unit<'a, '_>,
    entry: &Entry<'a, '_, '_>,
    name: gimli::DwAt,
) -> Result<Option<String>, gimli::Error> {
    let Some(value) = entry.attr_value(name)? else {
        return Ok(None);
    };
    Ok(Some(
        unit.attr_string(value)?.to_string_lossy().into_owned(),
    ))
}

fn constant(entry: &Entry, name: gimli::DwAt) -> Result<Option<i128>, gimli::Error> {
    // Unsigned first: sdata_value() reads the one-byte form of 200 as -56, and field
    // offsets use that form.
    Ok(entry.attr_value(name)?.and_then(|value| {
        value
            .udata_value()
            .map(i128::from)
            .or_else(|| value.sdata_value().map(i128::from))
    }))
}

fn size_of(entry: &Entry) -> Result<u64, gimli::Error> {
    Ok(constant(entry, gimli::DW_AT_byte_size)?.unwrap_or(0).max(0) as u64)
}

fn encoding(entry: &Entry) -> Result<Encoding, gimli::Error> {
    Ok(match entry.attr_value(gimli::DW_AT_encoding)? {
        Some(AttributeValue::Encoding(encoding)) => match encoding {
            gimli::DW_ATE_boolean => Encoding::Bool,
            gimli::DW_ATE_UTF => Encoding::Char,
            gimli::DW_ATE_float => Encoding::Float,
            gimli::DW_ATE_signed => Encoding::Signed,
            gimli::DW_ATE_unsigned => Encoding::Unsigned,
            _ => Encoding::Other,
        },
        _ => Encoding::Other,
    })
}

/// The source file of an entry.
fn declared_in<'a>(
    unit: &Unit<'a, '_>,
    entry: &Entry<'a, '_, '_>,
) -> Result<Option<PathBuf>, gimli::Error> {
    let index = match entry.attr_value(gimli::DW_AT_decl_file)? {
        Some(AttributeValue::FileIndex(index)) => index,
        _ => return Ok(None),
    };
    let Some(program) = &unit.line_program else {
        return Ok(None);
    };
    let header = program.header();
    let Some(file) = header.file(index) else {
        return Ok(None);
    };
    let text = |value| -> Result<String, gimli::Error> {
        Ok(unit.attr_string(value)?.to_string_lossy().into_owned())
    };
    let folder = unit
        .comp_dir
        .map(|text| text.to_string_lossy().into_owned());
    let mut path = PathBuf::from(folder.unwrap_or_default());
    if let Some(directory) = file.directory(header) {
        path.push(text(directory)?);
    }
    path.push(text(file.path_name())?);
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SAMANTHA_TEST_PROGRAM and SAMANTHA_TEST_ROOT name another program to read. This
    /// is how the macOS reader was tested on Linux: see DECISIONS.md.
    #[test]
    fn reads_a_given_program() {
        let (Ok(program), Ok(root)) = (
            std::env::var("SAMANTHA_TEST_PROGRAM"),
            std::env::var("SAMANTHA_TEST_ROOT"),
        ) else {
            return;
        };
        let bytes = std::fs::read(program).unwrap();
        let found = DebugInfo::read(&bytes, Path::new(&root)).unwrap();
        println!("crates: {:?}", found.crates);
        for item in &found.statics {
            println!(
                "{} {} at {:#x} writable={}",
                item.path,
                found.name(item.ty),
                item.address,
                item.writable
            );
        }
        assert!(!found.statics.is_empty());
    }
}

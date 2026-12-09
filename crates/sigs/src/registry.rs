use std::collections::{
   BTreeMap,
   HashMap,
   HashSet,
};

use phoenix_hook::image::Image;

use crate::{
   Found,
   index::{
      Isa,
      Op,
      Reg,
      Value,
      op,
   },
};

/// Every Phoenix build has this event, so its entry seeds the walk.
const SEED: &str = "MESSAGE_CREATE";
/// Seeds the walk over the session/domain reducers (`READY_SUPPLEMENTAL`,
/// `RESUMED`, etc.) whose slice sits separately from the main registry or
/// domain table. On Windows that slice is one domain of a second descriptor
/// table, which is walked whole.
const DOMAIN_SEED: &str = "READY_SUPPLEMENTAL";
/// An event every client handles. macOS Phoenix keeps it, with others, in a
/// flat table apart from the domain tables, which is walked only when the
/// walks above miss it.
const SPLIT_SEED: &str = "MESSAGE_UPDATE";
const MAX_NAME: usize = 64;

/// The layouts of a `libdiscord` domain reducer descriptor.
#[derive(Clone, Copy)]
enum Descriptor {
   /// `{domain_name_ptr, domain_name_len, domain_id, slice_ptr, slice_len}`,
   /// the table holding [`SEED`].
   WithId,
   /// `{domain_name_ptr, domain_name_len, slice_ptr, slice_len}`, Windows'
   /// table holding the [`DOMAIN_SEED`] slice along with `settings`
   /// (`USER_SETTINGS_PROTO_UPDATE`), `soundboard`, `stickers` and others.
   WithoutId,
}

impl Descriptor {
   const fn words(self) -> usize {
      match self {
         Self::WithId => 5,
         Self::WithoutId => 4,
      }
   }

   const fn slice_word(self) -> usize {
      self.words() - 2
   }
}

#[derive(Debug, flub::Error)]
pub enum Error {
   #[error("no gateway table holds {seed}")]
   NotFound { seed: &'static str },
   #[error("{} gateway tables hold {seed}", .slots.len())]
   Ambiguous {
      seed:  &'static str,
      slots: Vec<usize>,
   },
}

/// A gateway event that exists in the loaded target. Only
/// [`GatewayRegistry`] makes these, so holding one proves the event is live.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EventId(usize);

impl EventId {
   /// Position in [`GatewayRegistry::iter`] order.
   #[must_use]
   pub const fn index(self) -> usize {
      self.0
   }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct GatewayEntry {
   pub name:    String,
   /// All registry table slots holding this event's `{name_ptr, name_len,
   /// handler}` record. Android has one slot per event; desktop builds can
   /// emit duplicate copies of the static domain table across codegen units.
   pub slots:   Vec<usize>,
   pub handler: usize,
}

/// The target's gateway registry, walked from `SEED`.
///
/// The walk crosses either a flat `{name_ptr, name_len, handler}` table
/// (Android) or `libdiscord`'s 40-byte per-domain descriptor table (Desktop),
/// plus any separate `DOMAIN_SEED` slice (`READY_SUPPLEMENTAL`, etc.), or the
/// whole 32-byte descriptor table holding it (Windows).
#[derive(Default)]
pub struct GatewayRegistry {
   entries: Vec<GatewayEntry>,
   by_name: HashMap<String, EventId>,
}

impl GatewayRegistry {
   pub fn locate(image: &Image<'_>) -> Result<Self, Error> {
      let mut entries = locate_primary(image)?;
      match walk_flat(image, DOMAIN_SEED) {
         Ok(domains) => {
            for (seed_slot, domain) in domains {
               let table = session_table(image, &domain, seed_slot);
               merge_entries(&mut entries, domain);
               if let Some(table) = table {
                  merge_entries(&mut entries, table);
               }
            }
         },
         Err(Error::NotFound { .. }) => {},
         Err(err) => return Err(err),
      }

      // Windows build 2383 dispatches through a second copy of the table that
      // names events through its own strings, so every copy's slots are swapped.
      let split_only = !entries.iter().any(|entry| entry.name == SPLIT_SEED);
      for split in walk_split(image) {
         if split_only {
            // macOS dispatches MESSAGE_CREATE through the split table, whose
            // handler differs from the domain table's, which never runs.
            entries.retain(|known| {
               !split
                  .iter()
                  .any(|entry| entry.name == known.name && entry.handler != known.handler)
            });
         }
         merge_entries(&mut entries, split);
      }

      Ok(Self::from_entries(entries))
   }

   /// The registry [`Self::entries`] came from, on the same build.
   #[must_use]
   pub fn from_entries(entries: Vec<GatewayEntry>) -> Self {
      let by_name = entries
         .iter()
         .enumerate()
         .map(|(index, entry)| (entry.name.clone(), EventId(index)))
         .collect();
      Self { entries, by_name }
   }

   #[must_use]
   pub fn entries(&self) -> &[GatewayEntry] {
      &self.entries
   }

   #[must_use]
   pub fn id(&self, name: &str) -> Option<EventId> {
      self.by_name.get(name).copied()
   }

   /// # Panics
   ///
   /// When `id` came from another registry, which one process never has.
   #[must_use]
   pub fn entry(&self, id: EventId) -> &GatewayEntry {
      &self.entries[id.0]
   }

   pub fn iter(&self) -> impl Iterator<Item = (EventId, &GatewayEntry)> {
      self
         .entries
         .iter()
         .enumerate()
         .map(|(index, entry)| (EventId(index), entry))
   }

   /// The first word of a handler's `Ok`, the constant most handlers store
   /// through the hidden return pointer. Its niche moves between builds, and
   /// an `Ok` Phoenix reads as `Err` crashes it.
   pub fn ok_word(&self, image: &Image<'_>, isa: Isa) -> Found<u64> {
      let functions = image.functions();
      let mut votes = BTreeMap::<u64, usize>::new();
      let handlers = self
         .entries
         .iter()
         .map(|entry| {
            // Thumb handler pointers carry bit 0.
            if matches!(isa, Isa::Thumb2) { entry.handler & !1 } else { entry.handler }
         })
         .collect::<HashSet<usize>>();
      for handler in handlers {
         let at = functions.partition_point(|&(start, _)| start <= handler);
         let Some(&(start, end)) = at.checked_sub(1).map(|at| &functions[at]) else {
            continue;
         };
         if start != handler {
            continue;
         }
         // A handler that also returns an `Err` stores that tag too, so only
         // handlers storing one constant vote.
         let mut words = stored_results(&op::decode(image, isa, start, end), isa).into_iter();
         if let (Some(word), None) = (words.next(), words.next()) {
            *votes.entry(word).or_default() += 1;
         }
      }
      let mut ranked = votes.into_iter().collect::<Vec<(u64, usize)>>();
      ranked.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
      match ranked[..] {
         [] => Err("no handler stores a constant result".to_owned()),
         [(word, count), (other, next), ..] if count < 2 * next => Err(format!(
            "handler results split between {word:#x} ({count}) and {other:#x} ({next})"
         )),
         [(word, _), ..] => Ok(word),
      }
   }
}

/// The distinct pointer-sized constants `steps` store at offset 0 of the value
/// the hidden return pointer points at, following the pointer through moves
/// and spills to the stack or to slots off a frame register like `rbp`.
fn stored_results(steps: &[op::Step], isa: Isa) -> HashSet<u64> {
   let width = if matches!(isa, Isa::Thumb2) { 4 } else { 8 };
   let sp = isa.sp();
   let mut sret = HashSet::from([isa.sret()]);
   let mut spilled = HashSet::<(Reg, isize)>::new();
   let mut imms = HashMap::<Reg, u64>::new();
   let mut words = HashSet::new();
   let forget = |reg: Reg, sret: &mut HashSet<Reg>, imms: &mut HashMap<Reg, u64>| {
      sret.remove(&reg);
      imms.remove(&reg);
   };
   for step in steps {
      sret.retain(|&reg| step.writes & 1 << reg == 0);
      imms.retain(|&reg, _| step.writes & 1 << reg == 0);
      spilled.retain(|&(base, _)| base == sp || step.writes & 1 << base == 0);
      match step.op {
         Op::Imm { reg, value } => {
            sret.remove(&reg);
            imms.insert(reg, value);
         },
         Op::Move { dst, src } => {
            let (is_sret, imm) = (sret.contains(&src), imms.get(&src).copied());
            forget(dst, &mut sret, &mut imms);
            if is_sret {
               sret.insert(dst);
            }
            if let Some(imm) = imm {
               imms.insert(dst, imm);
            }
         },
         Op::Store {
            value: Value::Reg(reg),
            base,
            offset,
            size,
         } if size == width && !sret.contains(&base) => {
            if sret.contains(&reg) {
               spilled.insert((base, offset));
            } else {
               spilled.remove(&(base, offset));
            }
         },
         Op::Store {
            value,
            base,
            offset: 0,
            size,
         } if size == width && sret.contains(&base) => {
            let word = match value {
               Value::Imm(word) => Some(word),
               Value::Reg(reg) => imms.get(&reg).copied(),
            };
            words.extend(word);
         },
         Op::StorePair {
            values: [first, _],
            base,
            offset: 0,
            size,
         } if size == width && sret.contains(&base) => words.extend(imms.get(&first).copied()),
         Op::Load {
            reg,
            base,
            offset,
            size,
         } => {
            forget(reg, &mut sret, &mut imms);
            if size == width && spilled.contains(&(base, offset)) {
               sret.insert(reg);
            }
         },
         Op::Offset { reg, .. } => forget(reg, &mut sret, &mut imms),
         Op::LoadPair { regs, .. } => {
            for reg in regs {
               forget(reg, &mut sret, &mut imms);
            }
         },
         Op::Call(_) => {
            let clobbered = isa.caller_saved();
            sret.retain(|&reg| clobbered & (1 << reg) == 0);
            imms.retain(|&reg, _| clobbered & (1 << reg) == 0);
         },
         _ => {},
      }
   }
   words
}

/// Finds the primary event table(s) containing [`SEED`]. Supports both a
/// single flat table (Android) and one or more per-domain descriptor tables
/// (Desktop `libdiscord`).
fn locate_primary(image: &Image<'_>) -> Result<Vec<GatewayEntry>, Error> {
   let seeds = table_entries(image, SEED);
   if seeds.is_empty() {
      return Err(Error::NotFound { seed: SEED });
   }

   // Try walking domain descriptor tables anchored at each seed slice first.
   // Desktop builds can also keep flat split tables holding `SEED`, which
   // `walk_split` merges separately.
   let mut domain_entries = Vec::new();
   for &slot in &seeds {
      let slice_start = walk_slice_start(image, slot);
      if let Some(found) = walk_domains_from_slice(image, slice_start, Descriptor::WithId) {
         merge_entries(&mut domain_entries, found);
      }
   }
   if !domain_entries.is_empty() {
      return Ok(domain_entries);
   }

   match seeds.as_slice() {
      [slot] => Ok(walk_from_slot(image, *slot)),
      _ => {
         Err(Error::Ambiguous {
            seed:  SEED,
            slots: seeds,
         })
      },
   }
}

fn merge_entries(target: &mut Vec<GatewayEntry>, incoming: Vec<GatewayEntry>) {
   for entry in incoming {
      if let Some(existing) = target.iter_mut().find(|known| known.name == entry.name) {
         if existing.handler == entry.handler {
            for slot in entry.slots {
               if !existing.slots.contains(&slot) {
                  existing.slots.push(slot);
               }
            }
         }
      } else {
         target.push(entry);
      }
   }
}

fn entry(image: &Image<'_>, slot: usize) -> Option<GatewayEntry> {
   let ptr_size = image.pointer_width;
   let name = image.read_usize(slot)?;
   let len = image.read_usize(slot + ptr_size)?;
   let handler = image.read_usize(slot + 2 * ptr_size)?;
   if !(1..=MAX_NAME).contains(&len) || !image.is_function(handler) {
      return None;
   }
   let name = image.read(name, len)?;
   if !name
      .iter()
      .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
   {
      return None;
   }
   Some(GatewayEntry {
      name: String::from_utf8(name.to_vec()).ok()?,
      slots: vec![slot],
      handler,
   })
}

fn walk_slice_start(image: &Image<'_>, start: usize) -> usize {
   let stride = 3 * image.pointer_width;
   let mut first = start;
   while let Some(previous) = first.checked_sub(stride)
      && entry(image, previous).is_some()
   {
      first = previous;
   }
   first
}

fn walk_from_slot(image: &Image<'_>, start: usize) -> Vec<GatewayEntry> {
   let stride = 3 * image.pointer_width;
   let first = walk_slice_start(image, start);
   (0..)
      .map(|index| first + index * stride)
      .map_while(|slot| entry(image, slot))
      .collect()
}

/// Every flat table holding `seed`, paired with its seed slot. Desktop builds
/// can emit duplicate copies of a table across codegen units, sharing or
/// duplicating the event-name string.
fn walk_flat(
   image: &Image<'_>,
   seed: &'static str,
) -> Result<Vec<(usize, Vec<GatewayEntry>)>, Error> {
   let seeds = table_entries(image, seed);
   if seeds.is_empty() {
      return Err(Error::NotFound { seed });
   }
   Ok(seeds
      .into_iter()
      .map(|slot| (slot, walk_from_slot(image, slot)))
      .collect())
}

/// Every flat table holding [`SPLIT_SEED`]. macOS and Windows keep two copies,
/// each naming the event through its own copy of the string, and dispatch
/// through the second.
fn walk_split(image: &Image<'_>) -> Vec<Vec<GatewayEntry>> {
   table_entries(image, SPLIT_SEED)
      .into_iter()
      .map(|slot| walk_from_slot(image, slot))
      .collect()
}

/// The [`Descriptor::WithoutId`] table holding the [`DOMAIN_SEED`] record at
/// `seed_slot` that `domain` (its flat walk) found. The flat walk can run into
/// the slice before the session one, so each record up to `seed_slot` is tried
/// as the slice start, and a table counts only if it holds `seed_slot`.
fn session_table(
   image: &Image<'_>,
   domain: &[GatewayEntry],
   seed_slot: usize,
) -> Option<Vec<GatewayEntry>> {
   domain
      .iter()
      .filter_map(|entry| entry.slots.first().copied())
      .filter(|&slot| slot <= seed_slot)
      .rev()
      .filter_map(|slot| walk_domains_from_slice(image, slot, Descriptor::WithoutId))
      .find(|table| {
         table
            .iter()
            .any(|entry| entry.name == DOMAIN_SEED && entry.slots.contains(&seed_slot))
      })
}

/// Walks every whole `libdiscord` domain table, laid out as `layout`, with a
/// descriptor pointing at `slice_start`. A table counts once it has two
/// domains, so a lone descriptor that happens to point there is skipped.
/// Desktop builds can hold duplicate copies of a table, which merge.
fn walk_domains_from_slice(
   image: &Image<'_>,
   slice_start: usize,
   layout: Descriptor,
) -> Option<Vec<GatewayEntry>> {
   let ptr_size = image.pointer_width;
   let domain_stride = layout.words() * ptr_size;
   let slice_field = layout.slice_word() * ptr_size;

   let mut starts = image
      .pointers_to(slice_start)
      .into_iter()
      .filter_map(|ptr_slot| ptr_slot.checked_sub(slice_field))
      .filter(|&desc| domain_entries(image, desc, layout).is_some())
      .map(|mut first| {
         while let Some(prev) = first.checked_sub(domain_stride)
            && domain_entries(image, prev, layout).is_some()
         {
            first = prev;
         }
         first
      })
      .collect::<Vec<_>>();
   starts.sort_unstable();
   starts.dedup();

   let mut out = Vec::new();
   for first in starts {
      let mut table = Vec::new();
      let mut domains = 0usize;
      let mut cur = first;
      while let Some(slice_entries) = domain_entries(image, cur, layout) {
         domains += 1;
         merge_entries(&mut table, slice_entries);
         cur += domain_stride;
      }
      if domains >= 2 {
         merge_entries(&mut out, table);
      }
   }
   (!out.is_empty()).then_some(out)
}

/// Parses one `libdiscord` domain descriptor at `addr`, laid out as `layout`.
fn domain_entries(image: &Image<'_>, addr: usize, layout: Descriptor) -> Option<Vec<GatewayEntry>> {
   let ptr_size = image.pointer_width;
   let name_ptr = image.read_usize(addr)?;
   let name_len = image.read_usize(addr + ptr_size)?;
   let known_id = match layout {
      Descriptor::WithId => image.read_usize(addr + 2 * ptr_size)? <= 1024,
      Descriptor::WithoutId => true,
   };
   let slice = addr + layout.slice_word() * ptr_size;
   let slice_ptr = image.read_usize(slice)?;
   let slice_len = image.read_usize(slice + ptr_size)?;

   // The hooks swap handlers through these slots as aligned words.
   if !(1..=MAX_NAME).contains(&name_len)
      || !known_id
      || slice_len > 256
      || slice_ptr % ptr_size != 0
   {
      return None;
   }
   let name = image.read(name_ptr, name_len)?;
   if !name
      .iter()
      .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
   {
      return None;
   }
   let stride = 3 * ptr_size;
   let mut out = Vec::with_capacity(slice_len);
   for index in 0..slice_len {
      out.push(entry(image, slice_ptr + index * stride)?);
   }
   Some(out)
}

/// Sorted, deduplicated slot addresses for every `{name ptr, name len, handler}`
/// entry named `key` whose handler starts a function.
fn table_entries(image: &Image<'_>, key: &str) -> Vec<usize> {
   let ptr_size = image.pointer_width;
   let mut slots = Vec::new();
   for string in image.find_bytes_iter(key.as_bytes()) {
      for slot in image.pointers_to(string) {
         if image.read_usize(slot + ptr_size) != Some(key.len()) {
            continue;
         }
         if image
            .read_usize(slot + 2 * ptr_size)
            .is_some_and(|code| image.is_function(code))
         {
            slots.push(slot);
         }
      }
   }
   slots.sort_unstable();
   slots.dedup();
   slots
}

#[cfg(test)]
mod tests {
   use std::borrow::Cow;

   use phoenix_hook::image::{
      DataHits,
      Format,
      Segment,
   };

   use super::*;

   const CODE_BASE: usize = 0x1000;
   const DATA_BASE: usize = 0x10_0000;
   const WORD: usize = 8;

   struct Fixture {
      data: Vec<u8>,
   }

   impl Fixture {
      const fn new() -> Self {
         Self { data: Vec::new() }
      }

      fn align(&mut self) {
         let rem = self.data.len() % WORD;
         if rem != 0 {
            self.data.resize(self.data.len() + (WORD - rem), 0);
         }
      }

      fn pad_word(&mut self) {
         self.align();
         self.push_word(0);
      }

      fn push_word(&mut self, value: usize) -> usize {
         self.align();
         let addr = DATA_BASE + self.data.len();
         self.data.extend_from_slice(&(value as u64).to_le_bytes());
         addr
      }

      fn push_str(&mut self, text: &str) -> (usize, usize) {
         let addr = DATA_BASE + self.data.len();
         self.data.extend_from_slice(text.as_bytes());
         self.data.push(0);
         (addr, text.len())
      }

      fn push_slice(&mut self, entries: &[((usize, usize), usize)]) -> (usize, Vec<usize>) {
         self.align();
         let start = DATA_BASE + self.data.len();
         let mut slots = Vec::with_capacity(entries.len());
         for &((name_ptr, name_len), handler) in entries {
            let slot = self.push_word(name_ptr);
            self.push_word(name_len);
            self.push_word(handler);
            slots.push(slot);
         }
         (start, slots)
      }

      fn push_with_id_table(&mut self, domains: &[((usize, usize), usize, usize, usize)]) {
         self.pad_word();
         for &((name_ptr, name_len), id, slice_ptr, slice_len) in domains {
            self.push_word(name_ptr);
            self.push_word(name_len);
            self.push_word(id);
            self.push_word(slice_ptr);
            self.push_word(slice_len);
         }
         self.pad_word();
      }

      fn push_without_id_table(&mut self, domains: &[((usize, usize), usize, usize)]) {
         self.pad_word();
         for &((name_ptr, name_len), slice_ptr, slice_len) in domains {
            self.push_word(name_ptr);
            self.push_word(name_len);
            self.push_word(slice_ptr);
            self.push_word(slice_len);
         }
         self.pad_word();
      }

      fn into_image(self) -> Image<'static> {
         Image {
            path:            String::new(),
            format:          Format::Pe,
            build_id:        None,
            segments:        vec![
               Segment {
                  addr:       CODE_BASE,
                  bytes:      Cow::Owned(vec![0xC3; 0x1000]),
                  executable: true,
                  writable:   false,
               },
               Segment {
                  addr:       DATA_BASE,
                  bytes:      Cow::Owned(self.data),
                  executable: false,
                  writable:   false,
               },
            ],
            eh_frame_hdr:    None,
            arm_exidx:       None,
            pdata:           None,
            pointer_width:   WORD,
            function_starts: None,
            data_hits:       DataHits::default(),
         }
      }
   }

   fn entry_of<'a>(registry: &'a GatewayRegistry, name: &str) -> &'a GatewayEntry {
      let id = registry.id(name).unwrap_or_else(|| panic!("missing {name}"));
      registry.entry(id)
   }

   #[test]
   fn single_ready_supplemental_flat_table() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed = fixture.push_str("RESUMED");

      fixture.pad_word();
      let (_, primary_slots) = fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (_, domain_slots) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();

      let image = fixture.into_image();
      let registry = GatewayRegistry::locate(&image).expect("locates registry");

      assert_eq!(entry_of(&registry, "MESSAGE_CREATE").slots, primary_slots);
      assert_eq!(entry_of(&registry, "MESSAGE_CREATE").handler, CODE_BASE + 0x10);
      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![domain_slots[0]]
      );
      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").handler,
         CODE_BASE + 0x20
      );
      assert_eq!(entry_of(&registry, "RESUMED").slots, vec![domain_slots[1]]);
      assert_eq!(entry_of(&registry, "RESUMED").handler, CODE_BASE + 0x30);
   }

   #[test]
   fn duplicate_ready_supplemental_sharing_string_merges_slots() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed = fixture.push_str("RESUMED");

      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (_, copy_a) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (_, copy_b) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();

      let image = fixture.into_image();
      let registry = GatewayRegistry::locate(&image).expect("merges duplicate domain tables");

      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![copy_a[0], copy_b[0]]
      );
      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").handler,
         CODE_BASE + 0x20
      );
      assert_eq!(
         entry_of(&registry, "RESUMED").slots,
         vec![copy_a[1], copy_b[1]]
      );
   }

   #[test]
   fn duplicate_ready_supplemental_with_distinct_strings_merges_slots() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp_a = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed_a = fixture.push_str("RESUMED");
      let ready_supp_b = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed_b = fixture.push_str("RESUMED");

      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (_, copy_a) = fixture.push_slice(&[
         (ready_supp_a, CODE_BASE + 0x20),
         (resumed_a, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (_, copy_b) = fixture.push_slice(&[
         (ready_supp_b, CODE_BASE + 0x20),
         (resumed_b, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();

      let image = fixture.into_image();
      let registry =
         GatewayRegistry::locate(&image).expect("merges tables across distinct strings");

      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![copy_a[0], copy_b[0]]
      );
      assert_eq!(
         entry_of(&registry, "RESUMED").slots,
         vec![copy_a[1], copy_b[1]]
      );
   }

   #[test]
   fn duplicate_session_tables_merge_without_id_domains() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp_a = fixture.push_str("READY_SUPPLEMENTAL");
      let ready_supp_b = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed = fixture.push_str("RESUMED");
      let settings_event = fixture.push_str("USER_SETTINGS_PROTO_UPDATE");
      let session_name = fixture.push_str("session");
      let settings_name = fixture.push_str("settings");

      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);

      fixture.pad_word();
      let (session_ptr_a, session_slots_a) = fixture.push_slice(&[
         (ready_supp_a, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (settings_ptr_a, settings_slots_a) =
         fixture.push_slice(&[(settings_event, CODE_BASE + 0x40)]);
      fixture.push_without_id_table(&[
         (session_name, session_ptr_a, 2),
         (settings_name, settings_ptr_a, 1),
      ]);

      fixture.pad_word();
      let (session_ptr_b, session_slots_b) = fixture.push_slice(&[
         (ready_supp_b, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (settings_ptr_b, settings_slots_b) =
         fixture.push_slice(&[(settings_event, CODE_BASE + 0x40)]);
      fixture.push_without_id_table(&[
         (session_name, session_ptr_b, 2),
         (settings_name, settings_ptr_b, 1),
      ]);

      let image = fixture.into_image();
      let registry = GatewayRegistry::locate(&image).expect("merges duplicate session tables");

      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![session_slots_a[0], session_slots_b[0]]
      );
      assert_eq!(
         entry_of(&registry, "RESUMED").slots,
         vec![session_slots_a[1], session_slots_b[1]]
      );
      assert_eq!(
         entry_of(&registry, "USER_SETTINGS_PROTO_UPDATE").slots,
         vec![settings_slots_a[0], settings_slots_b[0]]
      );
   }

   #[test]
   fn duplicate_session_tables_with_adjacent_slices_find_both_descriptors() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed = fixture.push_str("RESUMED");
      let settings_event = fixture.push_str("USER_SETTINGS_PROTO_UPDATE");
      let session_name = fixture.push_str("session");
      let settings_name = fixture.push_str("settings");

      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);

      // Place both session slices back to back with no padding so `walk_from_slot`
      // walks across both copies in one contiguous run.
      fixture.pad_word();
      let (session_ptr_a, session_slots_a) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      let (session_ptr_b, session_slots_b) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();

      let (settings_ptr_a, settings_slots_a) =
         fixture.push_slice(&[(settings_event, CODE_BASE + 0x40)]);
      fixture.pad_word();
      let (settings_ptr_b, settings_slots_b) =
         fixture.push_slice(&[(settings_event, CODE_BASE + 0x40)]);

      fixture.push_without_id_table(&[
         (session_name, session_ptr_a, 2),
         (settings_name, settings_ptr_a, 1),
      ]);
      fixture.push_without_id_table(&[
         (session_name, session_ptr_b, 2),
         (settings_name, settings_ptr_b, 1),
      ]);

      let image = fixture.into_image();
      let registry = GatewayRegistry::locate(&image).expect("finds both adjacent session tables");

      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![session_slots_a[0], session_slots_b[0]]
      );
      assert_eq!(
         entry_of(&registry, "USER_SETTINGS_PROTO_UPDATE").slots,
         vec![settings_slots_a[0], settings_slots_b[0]]
      );
   }

   #[test]
   fn duplicate_ready_supplemental_with_different_handlers_keeps_consistent_slots() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      let ready_supp = fixture.push_str("READY_SUPPLEMENTAL");
      let resumed = fixture.push_str("RESUMED");
      let only_first = fixture.push_str("ONLY_FIRST");
      let only_second = fixture.push_str("ONLY_SECOND");

      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (_, copy_a) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x20),
         (resumed, CODE_BASE + 0x30),
         (only_first, CODE_BASE + 0x40),
      ]);
      fixture.pad_word();
      let (_, copy_b) = fixture.push_slice(&[
         (ready_supp, CODE_BASE + 0x28),
         (resumed, CODE_BASE + 0x30),
         (only_second, CODE_BASE + 0x50),
      ]);
      fixture.pad_word();

      let image = fixture.into_image();
      let registry =
         GatewayRegistry::locate(&image).expect("locates tables with differing handlers");

      // Every slot on an entry must hold that entry's handler so `gateway::swap`
      // does not fail with SwapConflict.
      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").handler,
         CODE_BASE + 0x20
      );
      assert_eq!(
         entry_of(&registry, "READY_SUPPLEMENTAL").slots,
         vec![copy_a[0]]
      );
      assert_eq!(
         entry_of(&registry, "RESUMED").slots,
         vec![copy_a[1], copy_b[1]]
      );
      assert_eq!(entry_of(&registry, "ONLY_FIRST").slots, vec![copy_a[2]]);
      assert_eq!(entry_of(&registry, "ONLY_SECOND").slots, vec![copy_b[2]]);
   }

   #[test]
   fn missing_tables_return_not_found() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");
      fixture.pad_word();
      fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();

      let image = fixture.into_image();
      assert!(matches!(
         walk_flat(&image, DOMAIN_SEED),
         Err(Error::NotFound { seed: DOMAIN_SEED })
      ));
      let registry = GatewayRegistry::locate(&image).expect("primary table alone still succeeds");
      assert!(registry.id(SEED).is_some());
      assert!(registry.id(DOMAIN_SEED).is_none());

      let empty = Fixture::new().into_image();
      assert!(matches!(
         GatewayRegistry::locate(&empty),
         Err(Error::NotFound { seed: SEED })
      ));
   }

   #[test]
   fn macos_domain_and_split_tables_with_distinct_strings() {
      let mut fixture = Fixture::new();
      // Place the split table's MESSAGE_CREATE string before the domain table's
      // copy so `locate_primary` must inspect every string hit.
      let split_msg_create_a = fixture.push_str("MESSAGE_CREATE");
      let split_msg_update_a = fixture.push_str("MESSAGE_UPDATE");
      let split_msg_create_b = fixture.push_str("MESSAGE_CREATE");
      let split_msg_update_b = fixture.push_str("MESSAGE_UPDATE");
      let domain_msg_create = fixture.push_str("MESSAGE_CREATE");
      let guild_create = fixture.push_str("GUILD_CREATE");
      let messages_domain = fixture.push_str("messages");
      let guilds_domain = fixture.push_str("guilds");

      fixture.pad_word();
      let (_, split_a) = fixture.push_slice(&[
         (split_msg_create_a, CODE_BASE + 0x20),
         (split_msg_update_a, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (_, split_b) = fixture.push_slice(&[
         (split_msg_create_b, CODE_BASE + 0x20),
         (split_msg_update_b, CODE_BASE + 0x30),
      ]);
      fixture.pad_word();
      let (msg_slice_ptr, _) = fixture.push_slice(&[(domain_msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (guild_slice_ptr, guild_slots) = fixture.push_slice(&[(guild_create, CODE_BASE + 0x40)]);
      fixture.push_with_id_table(&[
         (messages_domain, 1, msg_slice_ptr, 1),
         (guilds_domain, 2, guild_slice_ptr, 1),
      ]);

      let image = fixture.into_image();
      let registry = GatewayRegistry::locate(&image).expect("locates domain and split tables");

      assert_eq!(entry_of(&registry, "GUILD_CREATE").slots, guild_slots);
      assert_eq!(entry_of(&registry, "MESSAGE_CREATE").handler, CODE_BASE + 0x20);
      assert_eq!(
         entry_of(&registry, "MESSAGE_CREATE").slots,
         vec![split_a[0], split_b[0]]
      );
      assert_eq!(
         entry_of(&registry, "MESSAGE_UPDATE").slots,
         vec![split_a[1], split_b[1]]
      );
   }

   #[test]
   fn ambiguous_flat_primary_tables_still_error() {
      let mut fixture = Fixture::new();
      let msg_create = fixture.push_str("MESSAGE_CREATE");

      fixture.pad_word();
      let (_, copy_a) = fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();
      let (_, copy_b) = fixture.push_slice(&[(msg_create, CODE_BASE + 0x10)]);
      fixture.pad_word();

      let image = fixture.into_image();
      let err = GatewayRegistry::locate(&image)
         .err()
         .expect("duplicate flat primary tables should be ambiguous");
      match err {
         Error::Ambiguous { seed, slots } => {
            assert_eq!(seed, SEED);
            assert_eq!(slots, vec![copy_a[0], copy_b[0]]);
         },
         Error::NotFound { .. } => panic!("expected Ambiguous, got {err}"),
      }
   }
}

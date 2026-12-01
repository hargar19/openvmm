// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Servicing state kept in VTL2 memory across a guest-driven kexec.
//!
//! A record at the start of the kexec servicing area, the upper half of the
//! persisted protobuf range (see
//! [`loader_defs::shim::kexec_servicing_area_offset`]), says where the
//! encoded state is:
//!
//! - In VTL2 private pool pages, listed after the record. Linux never uses
//!   pool memory and kexec never places its segments there, so the pages
//!   survive the restart, and the state is bounded only by free pool memory.
//!   The pages are allocated after the pool's state is saved, so the next
//!   instance's DMA manager treats them as free; it is created after the
//!   state is read.
//! - Inline after the record, when there is no pool or it has no room.
//!
//! Room is reserved before devices shut down, so a state that does not fit
//! leaves the VM running.

use super::Vtl2ParamsMap;
use super::check_topology_below_area;
use super::map_dev_mem_page;
use anyhow::Context;
use bootloader_fdt_parser::ParsedBootDtInfo;
use cvm_tracing::CVM_ALLOWED;
use hvdef::HV_PAGE_SIZE;
use memory_range::MemoryRange;
use openhcl_dma_manager::AllocationVisibility;
use openhcl_dma_manager::DmaClientParameters;
use openhcl_dma_manager::LowerVtlPermissionPolicy;
use openhcl_dma_manager::OpenhclDmaClient;
use openhcl_dma_manager::OpenhclDmaManager;
use sparse_mmap::SparseMapping;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use user_driver::DmaClient;
use user_driver::memory::MemoryBlock;
use zerocopy::FromBytes;
use zerocopy::FromZeros;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;

/// Identifies a state stored inline, after `[magic, payload_len]`.
const INLINE_MAGIC: u64 = u64::from_le_bytes(*b"OHCLSVC1");
/// Identifies a state stored in private pool pages, described by a
/// [`PoolRecord`] and its [`Extent`]s.
const POOL_MAGIC: u64 = u64::from_le_bytes(*b"OHCLSVC2");
/// Identifies the kexec reboot reference time stored after the record.
const KEXEC_TRIGGER_MAGIC: u64 = u64::from_le_bytes(*b"OHCLKXTR");

/// Length of the `[magic, payload_len]` header of an inline state.
const INLINE_HEADER_LEN: u64 = 16;
/// Length of the `[magic, reference_time]` kexec trigger record.
const TRIGGER_LEN: u64 = 16;
/// Most pool allocations a state may span.
const MAX_POOL_EXTENTS: usize = 1024;
/// Name of the pool allocator for the state's pages.
const POOL_CLIENT_NAME: &str = "kexec_servicing_state";

/// Room to reserve, beyond the state's encoded size before devices shut down,
/// for what the servicing save adds afterwards: its timings and the log flush
/// result.
pub const POST_SHUTDOWN_HEADROOM: usize = 4096;

/// Describes a state in private pool pages. It is followed by
/// `extent_count` [`Extent`]s, in payload order.
#[repr(C)]
#[derive(Clone, Copy, Debug, IntoBytes, FromBytes, Immutable, KnownLayout)]
struct PoolRecord {
    magic: u64,
    payload_len: u64,
    /// CRC32 of the payload.
    crc32: u32,
    extent_count: u32,
}

/// Contiguous pool pages holding the next part of the payload.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoBytes, FromBytes, Immutable, KnownLayout)]
struct Extent {
    gpa: u64,
    len: u64,
}

fn pool_record_len(extent_count: usize) -> u64 {
    (size_of::<PoolRecord>() + extent_count * size_of::<Extent>()) as u64
}

/// Most extents a record can list in an `area_len` byte area, leaving room
/// for the trigger record.
fn max_pool_extents(area_len: u64) -> usize {
    let room =
        area_len.saturating_sub(pool_record_len(0) + TRIGGER_LEN) / size_of::<Extent>() as u64;
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .min(MAX_POOL_EXTENTS)
}

/// Bytes of an `area_len` byte area available for an inline payload.
fn inline_capacity(area_len: u64) -> u64 {
    area_len.saturating_sub(INLINE_HEADER_LEN)
}

/// Area offsets of the kexec trigger record, which follows a `record_len`
/// byte record.
fn trigger_range(record_len: u64) -> Range<u64> {
    let start = record_len.next_multiple_of(8);
    start..start + TRIGGER_LEN
}

/// Allocates `pages` pages as at most `max_chunks` allocations, halving the
/// request after each failure, since the pool allocates only contiguous
/// pages. Returns `None`, dropping any allocations made, if that fails.
fn allocate_in_chunks<T>(
    pages: u64,
    max_chunks: usize,
    mut alloc: impl FnMut(u64) -> Option<T>,
) -> Option<Vec<T>> {
    let mut chunks = Vec::new();
    let mut remaining = pages;
    let mut chunk = pages;
    while remaining > 0 {
        if chunks.len() == max_chunks {
            return None;
        }
        chunk = chunk.min(remaining);
        match alloc(chunk) {
            Some(allocation) => {
                chunks.push(allocation);
                remaining -= chunk;
            }
            None if chunk > 1 => chunk /= 2,
            None => return None,
        }
    }
    Some(chunks)
}

/// Checks that `extents` are disjoint pages within `pool` that can hold
/// `payload_len` bytes, and returns their total length.
fn validate_extents(
    extents: &[Extent],
    payload_len: u64,
    pool: &[MemoryRange],
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        !extents.is_empty(),
        "servicing state record lists no pool pages"
    );
    let mut total = 0u64;
    let mut ranges = Vec::with_capacity(extents.len());
    for &Extent { gpa, len } in extents {
        let range = gpa
            .checked_add(len)
            .and_then(|end| MemoryRange::try_new(gpa..end).ok())
            .filter(|range| !range.is_empty())
            .with_context(|| format!("invalid servicing state pages {gpa:#x}+{len:#x}"))?;
        anyhow::ensure!(
            pool.iter().any(|pool| pool.contains(&range)),
            "servicing state pages {range} are outside the private pool"
        );
        total = total
            .checked_add(len)
            .context("servicing state pages overflow")?;
        ranges.push(range);
    }
    ranges.sort_by_key(|range| range.start());
    anyhow::ensure!(
        ranges.windows(2).all(|w| w[0].end() <= w[1].start()),
        "servicing state pages overlap"
    );
    anyhow::ensure!(
        payload_len <= total,
        "servicing state of {payload_len} bytes exceeds its {total} bytes of pages"
    );
    Ok(total)
}

/// Maps validated `extents`, in payload order, next to each other in one
/// read-only mapping of `total` bytes, rather than one spanning the pool.
fn map_extents(extents: &[Extent], total: u64) -> anyhow::Result<SparseMapping> {
    let dev_mem = fs_err::File::open("/dev/mem")?;
    let mapping = SparseMapping::new(total as usize)
        .context("failed to create a sparse mapping for servicing state pages")?;
    let mut offset = 0;
    for extent in extents {
        mapping
            .map_file(
                offset,
                extent.len as usize,
                dev_mem.file(),
                extent.gpa,
                false,
            )
            .with_context(|| format!("failed to map servicing state pages at {:#x}", extent.gpa))?;
        offset += extent.len as usize;
    }
    Ok(mapping)
}

/// Where a reserved servicing state goes.
enum Backing {
    Inline,
    Pool {
        // Keeps the pages' allocator name in use until the kexec.
        _client: Arc<OpenhclDmaClient>,
        blocks: Vec<MemoryBlock>,
    },
}

/// Room for the kexec servicing state, reserved before devices shut down.
///
/// Dropping it frees any pool pages, so it must be kept until the kexec.
pub struct KexecStateStorage {
    area: SparseMapping,
    area_len: u64,
    capacity: u64,
    backing: Backing,
}

impl KexecStateStorage {
    /// Reserves room for an encoded servicing state of up to `max_len`
    /// bytes, in the private pool if it has room, otherwise inline.
    ///
    /// Must follow [`super::write_persisted_info`] for the same servicing
    /// operation, as the record must not overlap the topology protobuf.
    pub fn reserve(
        parsed: &ParsedBootDtInfo,
        dma_manager: &OpenhclDmaManager,
        max_len: usize,
    ) -> anyhow::Result<Self> {
        use loader_defs::shim::PersistedStateHeader;

        let area = parsed.vtl2_persisted_servicing_state;
        let header_ranges = [parsed.vtl2_persisted_header];
        let header: PersistedStateHeader = Vtl2ParamsMap::new(&header_ranges, false)
            .context("unable to map persisted header")?
            .read_plain(0)
            .context("failed to read persisted state header")?;
        anyhow::ensure!(
            header.magic == PersistedStateHeader::MAGIC,
            "persisted state header was not written"
        );
        check_topology_below_area(
            parsed.vtl2_persisted_protobuf_region,
            area,
            header.protobuf_payload_len,
        )?;

        let dev_mem = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/mem")?;
        let area_mapping = map_dev_mem_page(&dev_mem, area, true)?;

        let max_len = max_len as u64;
        let (capacity, backing) = match reserve_pool(
            dma_manager,
            max_len,
            max_pool_extents(area.len()),
        ) {
            Ok((client, blocks)) => (
                blocks.iter().map(|block| block.len() as u64).sum(),
                Backing::Pool {
                    _client: client,
                    blocks,
                },
            ),
            Err(pool_err) => {
                let capacity = inline_capacity(area.len());
                anyhow::ensure!(
                    max_len <= capacity,
                    "no room for a servicing state of up to {max_len} bytes: private pool: {pool_err:#}; persisted area: {capacity} bytes"
                );
                tracing::warn!(
                    CVM_ALLOWED,
                    error = %format!("{pool_err:#}"),
                    "storing the kexec servicing state in the persisted area"
                );
                (capacity, Backing::Inline)
            }
        };
        Ok(Self {
            area: area_mapping,
            area_len: area.len(),
            capacity,
            backing,
        })
    }

    /// Writes the encoded servicing state, then the record describing it, so
    /// an interrupted write leaves no state to restore.
    pub fn write(&self, state: &[u8]) -> anyhow::Result<()> {
        let len = state.len() as u64;
        anyhow::ensure!(
            len <= self.capacity,
            "servicing state of {len} bytes exceeds the {} bytes reserved",
            self.capacity
        );
        match &self.backing {
            Backing::Inline => {
                self.area.write_at(INLINE_HEADER_LEN as usize, state)?;
                self.area.write_at(0, [INLINE_MAGIC, len].as_bytes())?;
            }
            Backing::Pool { blocks, .. } => {
                let mut extents = Vec::with_capacity(blocks.len());
                let mut rest = state;
                for block in blocks {
                    let (chunk, tail) = rest.split_at(rest.len().min(block.len()));
                    block.write_at(0, chunk);
                    rest = tail;
                    extents.push(Extent {
                        gpa: (block.pfns()[0] - block.pfn_bias()) * HV_PAGE_SIZE,
                        len: block.len() as u64,
                    });
                }
                let record = PoolRecord {
                    magic: POOL_MAGIC,
                    payload_len: len,
                    crc32: crc32fast::hash(state),
                    extent_count: extents.len() as u32,
                };
                self.area
                    .write_at(size_of::<PoolRecord>(), extents.as_bytes())?;
                self.area
                    .write_at(size_of::<u64>(), &record.as_bytes()[size_of::<u64>()..])?;
                self.area.write_at(0, POOL_MAGIC.as_bytes())?;
            }
        }
        tracing::debug!(
            CVM_ALLOWED,
            payload_len = len,
            pool = matches!(self.backing, Backing::Pool { .. }),
            "persisted kexec servicing state"
        );
        Ok(())
    }

    /// Stores `now()`, sampled last, after the record for a written state of
    /// `payload_len` bytes.
    pub fn write_trigger_time(
        &self,
        payload_len: usize,
        now: impl FnOnce() -> u64,
    ) -> anyhow::Result<()> {
        let record_len = match &self.backing {
            Backing::Inline => INLINE_HEADER_LEN + payload_len as u64,
            Backing::Pool { blocks, .. } => pool_record_len(blocks.len()),
        };
        let trigger = trigger_range(record_len);
        anyhow::ensure!(
            trigger.end <= self.area_len,
            "no room for the kexec trigger time"
        );
        Ok(self.area.write_at(
            trigger.start as usize,
            [KEXEC_TRIGGER_MAGIC, now()].as_bytes(),
        )?)
    }
}

/// Allocates at least `max_len` bytes of private pool pages, as at most
/// `max_extents` allocations.
fn reserve_pool(
    dma_manager: &OpenhclDmaManager,
    max_len: u64,
    max_extents: usize,
) -> anyhow::Result<(Arc<OpenhclDmaClient>, Vec<MemoryBlock>)> {
    let client = dma_manager.new_client(DmaClientParameters {
        device_name: POOL_CLIENT_NAME.into(),
        lower_vtl_policy: LowerVtlPermissionPolicy::Any,
        allocation_visibility: AllocationVisibility::Private,
        persistent_allocations: true,
    })?;
    let pages = max_len.div_ceil(HV_PAGE_SIZE).max(1);
    let blocks = allocate_in_chunks(pages, max_extents, |chunk| {
        let block = client
            .allocate_dma_buffer((chunk * HV_PAGE_SIZE) as usize)
            .ok()?;
        block.contiguous_pfns().then_some(block)
    })
    .with_context(|| format!("no room for {pages} pages in {max_extents} allocations"))?;
    Ok((client, blocks))
}

/// Servicing state left in persisted memory by a kexec predecessor.
pub struct PersistedServicingState {
    pub state: Vec<u8>,
    /// Reference time when the predecessor requested the kexec reboot.
    pub kexec_trigger_time: Option<u64>,
    /// Time spent reading the state, for blackout analysis.
    pub timings: PersistedReadTimings,
}

/// Durations of the steps that read persisted servicing state.
#[derive(Debug, Default)]
pub struct PersistedReadTimings {
    /// Reading and validating the servicing state record.
    pub header: Duration,
    /// Mapping the servicing state area and any pool pages.
    pub map: Duration,
    /// Copying the payload and trigger time.
    pub copy: Duration,
}

/// Reads the servicing state a kexec predecessor left in persisted memory.
/// Returns `None` if no servicing state is stored.
///
/// Must run before the DMA manager is created, as pool pages holding the
/// state are free to it.
pub fn read_servicing_state_from_persisted(
    parsed: &ParsedBootDtInfo,
) -> anyhow::Result<Option<PersistedServicingState>> {
    let mut timings = PersistedReadTimings::default();
    let area = parsed.vtl2_persisted_servicing_state;

    let start = Instant::now();
    let ranges = [area];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state area")?;
    timings.map = start.elapsed();

    let start = Instant::now();
    let [magic, payload_len]: [u64; 2] = mapping
        .read_plain(0)
        .context("failed to read servicing state record")?;
    let (state, record_len) = match magic {
        INLINE_MAGIC => {
            anyhow::ensure!(
                payload_len <= inline_capacity(area.len()),
                "servicing state payload len {payload_len} exceeds area capacity {}",
                inline_capacity(area.len()),
            );
            timings.header = start.elapsed();

            let start = Instant::now();
            let mut state = vec![0u8; payload_len as usize];
            mapping
                .read_at(INLINE_HEADER_LEN as usize, &mut state)
                .context("failed to read servicing state")?;
            timings.copy = start.elapsed();
            (state, INLINE_HEADER_LEN + payload_len)
        }
        POOL_MAGIC => {
            let record: PoolRecord = mapping
                .read_plain(0)
                .context("failed to read servicing state record")?;
            let count = record.extent_count as usize;
            anyhow::ensure!(
                count <= max_pool_extents(area.len()),
                "servicing state record lists {count} pool extents"
            );
            let mut extents = vec![Extent::new_zeroed(); count];
            mapping
                .read_at(size_of::<PoolRecord>(), extents.as_mut_bytes())
                .context("failed to read servicing state extents")?;
            let pool = parsed
                .private_pool_ranges
                .iter()
                .map(|range| range.range)
                .collect::<Vec<_>>();
            let total = validate_extents(&extents, record.payload_len, &pool)?;
            timings.header = start.elapsed();

            let start = Instant::now();
            let pool_mapping = map_extents(&extents, total)?;
            timings.map += start.elapsed();

            let start = Instant::now();
            let mut state = vec![0u8; record.payload_len as usize];
            pool_mapping
                .read_at(0, &mut state)
                .context("failed to read servicing state")?;
            anyhow::ensure!(
                crc32fast::hash(&state) == record.crc32,
                "servicing state checksum mismatch"
            );
            timings.copy = start.elapsed();
            (state, pool_record_len(count))
        }
        _ => {
            tracing::debug!(CVM_ALLOWED, "no persisted servicing state stored");
            return Ok(None);
        }
    };
    tracing::debug!(
        CVM_ALLOWED,
        payload_len = state.len(),
        pool = magic == POOL_MAGIC,
        "read servicing state from persisted memory"
    );

    let trigger = trigger_range(record_len);
    let kexec_trigger_time = if trigger.end <= area.len() {
        let [magic, time]: [u64; 2] = mapping
            .read_plain(trigger.start as usize)
            .context("failed to read kexec trigger time")?;
        (magic == KEXEC_TRIGGER_MAGIC).then_some(time)
    } else {
        None
    };

    Ok(Some(PersistedServicingState {
        state,
        kexec_trigger_time,
        timings,
    }))
}

/// Persisted servicing state whose record was already invalidated.
pub struct PersistedStateToZero {
    region: MemoryRange,
    len: u64,
}

impl PersistedStateToZero {
    /// Zero the stale record, inline payload and kexec trigger record. Pool
    /// pages are not touched, as they may be in use by then; the pool zeroes
    /// pages when it allocates them.
    pub fn zero(self) -> anyhow::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        let ranges = [self.region];
        Vtl2ParamsMap::new_writeable(&ranges)
            .context("failed to map persisted servicing state area")?
            .write_at(0, &vec![0u8; self.len as usize])
            .context("failed to zero servicing state area")?;
        tracing::debug!(CVM_ALLOWED, "zeroed persisted servicing state");
        Ok(())
    }
}

/// Invalidate the servicing state record so the servicing state cannot be
/// restored again. Zeroing the rest of the area is left to the caller, so it
/// can be done outside the servicing blackout.
pub fn invalidate_persisted_servicing_state(
    parsed: &ParsedBootDtInfo,
) -> anyhow::Result<PersistedStateToZero> {
    let area = parsed.vtl2_persisted_servicing_state;
    let ranges = [area];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state area")?;
    let [magic, payload_len]: [u64; 2] = mapping
        .read_plain(0)
        .context("failed to read servicing state record")?;
    let record_len = match magic {
        INLINE_MAGIC => {
            (payload_len <= inline_capacity(area.len())).then_some(INLINE_HEADER_LEN + payload_len)
        }
        POOL_MAGIC => {
            let record: PoolRecord = mapping
                .read_plain(0)
                .context("failed to read servicing state record")?;
            let count = record.extent_count as usize;
            (count <= max_pool_extents(area.len())).then(|| pool_record_len(count))
        }
        // Without a record, the area may hold the end of a large topology
        // protobuf, so leave it untouched.
        _ => {
            return Ok(PersistedStateToZero {
                region: area,
                len: 0,
            });
        }
    };
    mapping.write_at(0, [0u64; 2].as_bytes())?;
    tracing::debug!(CVM_ALLOWED, "invalidated persisted servicing state");

    let len = record_len.map_or(0, |len| trigger_range(len).end.min(area.len()));
    Ok(PersistedStateToZero { region: area, len })
}

/// Clear servicing state after it has been decoded successfully.
pub fn clear_servicing_state_from_persisted(parsed: &ParsedBootDtInfo) -> anyhow::Result<()> {
    invalidate_persisted_servicing_state(parsed)?.zero()
}

#[cfg(test)]
mod tests {
    use super::Extent;
    use super::INLINE_HEADER_LEN;
    use super::MAX_POOL_EXTENTS;
    use super::allocate_in_chunks;
    use super::check_topology_below_area;
    use super::max_pool_extents;
    use super::pool_record_len;
    use super::trigger_range;
    use super::validate_extents;
    use loader_defs::shim::PERSISTED_STATE_REGION_SIZE;
    use loader_defs::shim::kexec_servicing_area_offset;
    use memory_range::MemoryRange;
    use test_with_tracing::test;

    const PAGE: u64 = 0x1000;

    /// The protobuf range and kexec servicing area of a persisted state
    /// region of `region_len` bytes, including its header page.
    fn layout(region_len: u64) -> (MemoryRange, MemoryRange) {
        let protobuf = MemoryRange::new(0x10_1000..0x10_0000 + region_len);
        let (_, area) = protobuf.split_at_offset(kexec_servicing_area_offset(protobuf.len()));
        (protobuf, area)
    }

    #[test]
    fn topology_overlapping_area_is_rejected() {
        let (protobuf, area) = layout(PERSISTED_STATE_REGION_SIZE);
        let topology_len = area.start() - protobuf.start();
        check_topology_below_area(protobuf, area, topology_len).unwrap();
        assert!(check_topology_below_area(protobuf, area, topology_len + 1).is_err());
    }

    #[test]
    fn trigger_record_follows_record() {
        // Matches the inline layout of earlier versions.
        assert_eq!(
            trigger_range(INLINE_HEADER_LEN),
            INLINE_HEADER_LEN..INLINE_HEADER_LEN + 16
        );
        let trigger = trigger_range(INLINE_HEADER_LEN + 5);
        assert!(trigger.start >= INLINE_HEADER_LEN + 5);
        assert!(trigger.start.is_multiple_of(8));
        assert_eq!(trigger_range(pool_record_len(3)).start, pool_record_len(3));
    }

    #[test]
    fn pool_record_fits_any_area() {
        // The smallest area, from a 20-page region that could not grow.
        let (_, area) = layout(20 * PAGE);
        let max = max_pool_extents(area.len());
        assert_eq!(max, MAX_POOL_EXTENTS);
        assert!(trigger_range(pool_record_len(max)).end <= area.len());
        assert_eq!(max_pool_extents(PAGE), (PAGE as usize - 40) / 16);
        assert_eq!(max_pool_extents(0), 0);
    }

    /// A first-fit allocator over free runs of pages.
    fn first_fit(free: &mut [u64], pages: u64) -> Option<u64> {
        let run = free.iter_mut().find(|run| **run >= pages)?;
        *run -= pages;
        Some(pages)
    }

    #[test]
    fn chunks_split_across_fragmented_pool() {
        let mut free = vec![5, 3, 1, 1];
        let chunks = allocate_in_chunks(8, 16, |pages| first_fit(&mut free, pages)).unwrap();
        assert_eq!(chunks, [4, 2, 1, 1]);
        assert_eq!(chunks.iter().sum::<u64>(), 8);

        let mut free = vec![16];
        assert_eq!(
            allocate_in_chunks(8, 1, |pages| first_fit(&mut free, pages)).unwrap(),
            [8]
        );
    }

    #[test]
    fn chunks_fail_without_room() {
        let mut free = vec![2, 2];
        assert!(allocate_in_chunks(5, 16, |pages| first_fit(&mut free, pages)).is_none());
        let mut free = vec![1; 8];
        assert!(allocate_in_chunks(8, 4, |pages| first_fit(&mut free, pages)).is_none());
    }

    #[test]
    fn extents_must_be_disjoint_pool_pages() {
        let pool = [
            MemoryRange::new(0x100_0000..0x110_0000),
            MemoryRange::new(0x200_0000..0x210_0000),
        ];
        let extent = |gpa, len| Extent { gpa, len };
        let valid = [extent(0x200_0000, 2 * PAGE), extent(0x100_0000, PAGE)];
        assert_eq!(validate_extents(&valid, 3 * PAGE, &pool).unwrap(), 3 * PAGE);
        validate_extents(&valid, 3 * PAGE - 1, &pool).unwrap();

        let invalid: &[(&[Extent], u64)] = &[
            (&[], 0),
            (&valid, 3 * PAGE + 1),
            (&[extent(0x100_0800, PAGE)], 1),
            (&[extent(0x100_0000, 0x800)], 1),
            (&[extent(0x100_0000, 0)], 0),
            (&[extent(0x300_0000, PAGE)], 1),
            (&[extent(0x10f_f000, 2 * PAGE)], 1),
            (&[extent(u64::MAX - 0xfff, PAGE)], 1),
            (&[extent(0x100_0000, 2 * PAGE), extent(0x100_1000, PAGE)], 1),
        ];
        for (extents, payload_len) in invalid {
            assert!(
                validate_extents(extents, *payload_len, &pool).is_err(),
                "{extents:x?} {payload_len:#x}"
            );
        }
    }
}

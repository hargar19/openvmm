// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Underhill (paravisor) definitions.

use bitfield_struct::bitfield;
use core::mem::size_of;
use hvdef::HV_PAGE_SIZE;
#[cfg(feature = "inspect")]
use inspect::Inspect;
use open_enum::open_enum;
use static_assertions::const_assert_eq;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;

// Number of pages for each type of parameter in the vtl 2 unmeasured config
// region.
/// Size in pages for the SLIT.
pub const PARAVISOR_CONFIG_SLIT_SIZE_PAGES: u64 = 20;
/// Size in pages for the PPTT.
pub const PARAVISOR_CONFIG_PPTT_SIZE_PAGES: u64 = 20;
/// Size in pages for the device tree.
pub const PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES: u64 = 64;

/// The maximum size in pages of the unmeasured vtl 2 config region.
pub const PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_PAGE_COUNT_MAX: u64 =
    PARAVISOR_CONFIG_SLIT_SIZE_PAGES
        + PARAVISOR_CONFIG_PPTT_SIZE_PAGES
        + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES;

// Page indices for different parameters within the unmeasured vtl 2 config region.
/// The page index to the SLIT.
pub const PARAVISOR_CONFIG_SLIT_PAGE_INDEX: u64 = 0;
/// The page index to the PPTT.
pub const PARAVISOR_CONFIG_PPTT_PAGE_INDEX: u64 =
    PARAVISOR_CONFIG_SLIT_PAGE_INDEX + PARAVISOR_CONFIG_SLIT_SIZE_PAGES;
/// The page index to the device tree.
pub const PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX: u64 =
    PARAVISOR_CONFIG_PPTT_PAGE_INDEX + PARAVISOR_CONFIG_PPTT_SIZE_PAGES;
/// Base index for the unmeasured vtl 2 config region
pub const PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_BASE_INDEX: u64 =
    PARAVISOR_CONFIG_SLIT_PAGE_INDEX;

/// Size in pages for the SNP CPUID pages.
pub const PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES: u64 = 2;
/// Size in pages for the VMSA page.
pub const PARAVISOR_RESERVED_VTL2_SNP_VMSA_SIZE_PAGES: u64 = 1;
/// Size in pages for the secrets page.
pub const PARAVISOR_RESERVED_VTL2_SNP_SECRETS_SIZE_PAGES: u64 = 1;

/// Total size of the reserved vtl2 range.
pub const PARAVISOR_RESERVED_VTL2_PAGE_COUNT_MAX: u64 = PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES
    + PARAVISOR_RESERVED_VTL2_SNP_VMSA_SIZE_PAGES
    + PARAVISOR_RESERVED_VTL2_SNP_SECRETS_SIZE_PAGES;

// Page indices for reserved vtl2 ranges, ranges that are marked as reserved to
// both the kernel and usermode. Today, these are SNP specific pages.
//
// TODO SNP: Does the kernel require that the CPUID and secrets pages are
// persisted, or after the kernel boots, and usermode reads them, can we discard
// them?
//
/// The page index to the SNP VMSA page.
pub const PARAVISOR_RESERVED_VTL2_SNP_VMSA_PAGE_INDEX: u64 = 0;
/// The page index to the first SNP CPUID page.
pub const PARAVISOR_RESERVED_VTL2_SNP_CPUID_PAGE_INDEX: u64 =
    PARAVISOR_RESERVED_VTL2_SNP_VMSA_PAGE_INDEX + PARAVISOR_RESERVED_VTL2_SNP_VMSA_SIZE_PAGES;
/// The page index to the first SNP secrets page.
pub const PARAVISOR_RESERVED_VTL2_SNP_SECRETS_PAGE_INDEX: u64 =
    PARAVISOR_RESERVED_VTL2_SNP_CPUID_PAGE_INDEX + PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES;

// Number of pages for each type of parameter in the vtl 2 measured config
// region.
/// Size in pages the list of accepted memory
pub const PARAVISOR_MEASURED_VTL2_CONFIG_ACCEPTED_MEMORY_SIZE_PAGES: u64 = 1;

/// Size in pages of VTL2 specific measured config
pub const PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES: u64 = 1;

/// Size in pages for the per-page expected-hashes region. Holds one
/// SHA-384 (48 bytes) per unmeasured (shared) 4 KB page in the IGVM, so the
/// boot shim can identify which individual pages diverged from the
/// measured baseline rather than only knowing "the combined hash was
/// wrong". Sized generously: 256 pages = 1 MB / 48 B per hash = 21_845
/// hashes max, comfortably above the ~16 K unmeasured pages on debug SNP
/// images. Placed after PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES so that
/// PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX stays where existing
/// consumers expect it and only new readers need to know about the new
/// region.
pub const PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_SIZE_PAGES: u64 = 256;

/// Count for vtl 2 measured config region size.
pub const PARAVISOR_MEASURED_VTL2_CONFIG_REGION_PAGE_COUNT: u64 =
    PARAVISOR_MEASURED_VTL2_CONFIG_ACCEPTED_MEMORY_SIZE_PAGES
        + PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES
        + PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_SIZE_PAGES;

// Measured config comes after the unmeasured config
/// The page index to the list of accepted pages
pub const PARAVISOR_MEASURED_VTL2_CONFIG_ACCEPTED_MEMORY_PAGE_INDEX: u64 =
    PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_BASE_INDEX
        + PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_PAGE_COUNT_MAX;

/// The page index for measured VTL2 config.
pub const PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX: u64 =
    PARAVISOR_MEASURED_VTL2_CONFIG_ACCEPTED_MEMORY_PAGE_INDEX
        + PARAVISOR_MEASURED_VTL2_CONFIG_ACCEPTED_MEMORY_SIZE_PAGES;

/// The page index for the per-page expected-hashes region.
///
/// Deliberately placed AFTER `PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX`
/// (rather than between it and the accepted-memory page): this keeps
/// `PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX` at exactly the same offset
/// as before this region was added, so any consumer that only reads the
/// existing measured config page continues to work unchanged. Only
/// consumers that opt in to reading per-page expected hashes need to
/// know this index exists.
pub const PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_PAGE_INDEX: u64 =
    PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX + PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES;

/// The maximum size in pages out of all isolation architectures.
pub const PARAVISOR_VTL2_CONFIG_REGION_PAGE_COUNT_MAX: u64 =
    PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_PAGE_COUNT_MAX
        + PARAVISOR_MEASURED_VTL2_CONFIG_REGION_PAGE_COUNT; // TODO: const fn max or macro possible?

// Default memory information.
/// The default base address for the paravisor, 128MB.
pub const PARAVISOR_DEFAULT_MEMORY_BASE_ADDRESS: u64 = 128 * 1024 * 1024;
/// The default page count for the memory size for the paravisor, 64MB.
pub const PARAVISOR_DEFAULT_MEMORY_PAGE_COUNT: u64 = 64 * 1024 * 1024 / HV_PAGE_SIZE;
/// The base VA for the local map, if present.
pub const PARAVISOR_LOCAL_MAP_VA: u64 = 0x200000;
/// The base size in bytes for the local map, if present.
pub const PARAVISOR_LOCAL_MAP_SIZE: u64 = 0x200000;

open_enum! {
    /// Underhill command line policy.
    #[derive(IntoBytes, Immutable, KnownLayout, FromBytes)]
    pub enum CommandLinePolicy : u16 {
        /// Use the static command line encoded only.
        STATIC = 0,
        /// Append the host provided value in the device tree /chosen node to
        /// the static command line.
        APPEND_CHOSEN = 1,
    }
}

/// Maximum static command line size.
pub const COMMAND_LINE_SIZE: usize = 4092;

/// Command line information. This structure is an exclusive measured page.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct ParavisorCommandLine {
    /// The policy Underhill should use.
    pub policy: CommandLinePolicy,
    /// The length of the command line.
    pub static_command_line_len: u16,
    /// The static command line. This is a valid utf8 string of length described
    /// by the field above. This field should normally not be used, instead the
    /// corresponding [`Self::command_line`] function should be used that
    /// returns a [`&str`].
    pub static_command_line: [u8; COMMAND_LINE_SIZE],
}

impl ParavisorCommandLine {
    /// Read the static command line as a [`&str`]. Returns None if the bytes
    /// are not a valid [`&str`].
    pub fn command_line(&self) -> Option<&str> {
        core::str::from_utf8(&self.static_command_line[..self.static_command_line_len as usize])
            .ok()
    }
}

const_assert_eq!(size_of::<ParavisorCommandLine>(), HV_PAGE_SIZE as usize);

/// Describes a region of guest memory.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes, PartialEq)]
pub struct PageRegionDescriptor {
    /// Guest physical page number for the base of this region.
    pub base_page_number: u64,
    /// Number of pages in this region. 0 means this region is not valid.
    pub page_count: u64,
}

#[cfg(feature = "inspect")]
impl Inspect for PageRegionDescriptor {
    fn inspect(&self, req: inspect::Request<'_>) {
        let pages = self.pages();

        match pages {
            None => {
                req.ignore();
            }
            Some((base, count)) => {
                req.respond()
                    .field("base_page_number", base)
                    .field("page_count", count);
            }
        }
    }
}

impl PageRegionDescriptor {
    /// An empty region.
    pub const EMPTY: Self = PageRegionDescriptor {
        base_page_number: 0,
        page_count: 0,
    };

    /// Create a new page region descriptor with the given base page and page count.
    pub fn new(base_page_number: u64, page_count: u64) -> Self {
        PageRegionDescriptor {
            base_page_number,
            page_count,
        }
    }

    /// Returns `Some((base page number, page count))` described by the descriptor, if valid.
    pub fn pages(&self) -> Option<(u64, u64)> {
        if self.page_count != 0 {
            Some((self.base_page_number, self.page_count))
        } else {
            None
        }
    }
}

/// The header field of the imported pages region page.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes, PartialEq)]
pub struct ImportedRegionsPageHeader {
    /// The cryptographic hash of the unaccepted pages.
    pub sha384_hash: [u8; 48],
}

/// Describes a region of guest memory that has been imported into VTL2.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes, PartialEq)]
pub struct ImportedRegionDescriptor {
    /// Guest physical page number for the base of this region.
    pub base_page_number: u64,
    /// Number of pages in this region. 0 means this region is not valid.
    pub page_count: u64,
    /// Whether the pages in this region were accepted during the import process.
    pub accepted: u8,
    /// Padding
    padding: [u8; 7],
}

#[cfg(feature = "inspect")]
impl Inspect for ImportedRegionDescriptor {
    fn inspect(&self, req: inspect::Request<'_>) {
        let pages = self.pages();

        match pages {
            None => {
                req.ignore();
            }
            Some((base, count, accepted)) => {
                req.respond()
                    .field("base_page_number", base)
                    .field("page_count", count)
                    .field("accepted", accepted);
            }
        }
    }
}

impl ImportedRegionDescriptor {
    /// An empty region.
    pub const EMPTY: Self = ImportedRegionDescriptor {
        base_page_number: 0,
        page_count: 0,
        accepted: false as u8,
        padding: [0; 7],
    };

    /// Create a new page region descriptor with the given base page and page count.
    pub fn new(base_page_number: u64, page_count: u64, accepted: bool) -> Self {
        ImportedRegionDescriptor {
            base_page_number,
            page_count,
            accepted: accepted as u8,
            padding: [0; 7],
        }
    }

    /// Returns `Some((base page number, page count, accepted))` described by the descriptor, if valid.
    pub fn pages(&self) -> Option<(u64, u64, bool)> {
        if self.page_count != 0 {
            Some((self.base_page_number, self.page_count, self.accepted != 0))
        } else {
            None
        }
    }
}

/// Magic identifier at the start of the per-page expected-hashes region.
/// Chosen so an older tool inspecting the region can recognise it. Bytes
/// spell `EPHS` in ASCII, little-endian encoded.
pub const EXPECTED_PAGE_HASHES_MAGIC: u32 = u32::from_le_bytes(*b"EPHS");

/// Current layout version of `ExpectedPageHashesHeader` + its trailing
/// array. Bumped only on incompatible changes.
pub const EXPECTED_PAGE_HASHES_VERSION: u32 = 1;

/// Header at page 0 of the measured per-page expected-hashes region
/// (`PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_PAGE_INDEX`). Followed
/// immediately by an array of `ExpectedPageHash` entries. Contents are
/// zero-padded to fill the region.
///
/// Entry ordering: matches the shim's walk of
/// `imported_regions().filter(!already_accepted)`, one entry per 4 KB
/// page in ascending GPA order.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes, PartialEq)]
pub struct ExpectedPageHashesHeader {
    /// `EXPECTED_PAGE_HASHES_MAGIC`.
    pub magic: u32,
    /// `EXPECTED_PAGE_HASHES_VERSION`.
    pub version: u32,
    /// Number of `ExpectedPageHash` entries that follow.
    pub page_hash_count: u32,
    /// Reserved, must be zero.
    pub reserved: u32,
}

/// SHA-384 of one 4 KB unmeasured (shared) IGVM page, zero-extended to 4
/// KB before hashing (matching the combined hash in
/// `ImportedRegionsPageHeader::sha384_hash`).
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes, PartialEq)]
pub struct ExpectedPageHash {
    /// SHA-384 of the page contents.
    pub sha384_hash: [u8; 48],
}

/// Maximum number of `ExpectedPageHash` entries the region can hold,
/// given `PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_SIZE_PAGES` pages
/// minus the header.
pub const EXPECTED_PAGE_HASH_MAX_COUNT: usize =
    (PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_HASHES_SIZE_PAGES as usize * HV_PAGE_SIZE as usize
        - size_of::<ExpectedPageHashesHeader>())
        / size_of::<ExpectedPageHash>();

/// Measured config about linux loaded into VTL0.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
#[cfg_attr(feature = "inspect", derive(Inspect))]
pub struct LinuxInfo {
    /// The memory the kernel was loaded into.
    pub kernel_region: PageRegionDescriptor,
    /// The gpa entrypoint of the kernel.
    pub kernel_entrypoint: u64,
    /// The memory region the initrd was loaded into.
    pub initrd_region: PageRegionDescriptor,
    /// The size of the initrd in bytes.
    pub initrd_size: u64,
    /// An ASCII command line to use for the kernel.
    pub command_line: PageRegionDescriptor,
}

/// Measured config about UEFI loaded into VTL0.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
#[cfg_attr(feature = "inspect", derive(Inspect))]
pub struct UefiInfo {
    /// The information about where UEFI's firmware and misc pages are.
    pub firmware: PageRegionDescriptor,
    /// The location of VTL0's VP context data.
    pub vtl0_vp_context: PageRegionDescriptor,
}

/// Measured config about what this image can support loading in VTL0.
#[cfg_attr(feature = "inspect", derive(Inspect))]
#[bitfield(u64)]
#[derive(IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct SupportedVtl0LoadInfo {
    /// This image supports UEFI.
    #[bits(1)]
    pub uefi_supported: bool,
    /// This image supports PCAT.
    #[bits(1)]
    pub pcat_supported: bool,
    /// This image supports Linux Direct.
    #[bits(1)]
    pub linux_direct_supported: bool,
    /// Currently reserved.
    #[bits(61)]
    pub reserved: u64,
}

/// Paravisor measured config information for vtl 0. Unlike the previous loader
/// block which contains dynamic parameter info written by the host, this config
/// information is known at file build time, measured, and deposited as part of
/// the initial launch data.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
#[cfg_attr(feature = "inspect", derive(Inspect))]
pub struct ParavisorMeasuredVtl0Config {
    /// Magic value. Must be [`Self::MAGIC`].
    pub magic: u64,
    /// Supported VTL0 images.
    pub supported_vtl0: SupportedVtl0LoadInfo,
    /// If UEFI is supported, information about UEFI for VTL0.
    pub uefi_info: UefiInfo,
    /// If Linux is supported, information about Linux for VTL0.
    pub linux_info: LinuxInfo,
}

impl ParavisorMeasuredVtl0Config {
    /// Magic value for the measured config, which is "OHCLVTL0".
    pub const MAGIC: u64 = 0x4F48434C56544C30;
}

/// The physical page number for where the vtl 0 measured config is stored, x86_64.
/// This address is guaranteed to exist in the guest address space as it is
/// where the ISR table is located at reset.
pub const PARAVISOR_VTL0_MEASURED_CONFIG_BASE_PAGE_X64: u64 = 0;

/// The physical page number for where the vtl 0 measured config is stored, aarch64.
/// Not obvious about guaranteed existence. 16MiB might be a reasonable assumption as:
/// * UEFI uses the GPA range of [0; 0x800000), after that there are page tables,
///   stack, and the config blob at GPA 0x824000,
/// * Gen 2 VMs don't work with less than 32MiB,
/// * the loaders have checks for overlap.
pub const PARAVISOR_VTL0_MEASURED_CONFIG_BASE_PAGE_AARCH64: u64 = 16 << (20 - 12);

/// Paravisor measured config for vtl2.
///
/// Followed in place by the optional `ProductPolicy` body at
/// [`PRODUCT_POLICY_INLINE_OFFSET`]; `product_policy_size == 0` (the
/// pre-feature zero-filled tail) means absent.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
#[cfg_attr(feature = "inspect", derive(Inspect))]
pub struct ParavisorMeasuredVtl2Config {
    /// Magic value. Must be [`Self::MAGIC`].
    pub magic: u64,
    /// The bit offset of vTOM, if non-zero.
    pub vtom_offset_bit: u8,
    /// Padding.
    pub padding: [u8; 7],
    /// Byte length of the inline `ProductPolicy` body, or `0` if
    /// absent.
    pub product_policy_size: u32,
    /// Reserved; must be zero.
    pub reserved: [u8; 4],
}

impl ParavisorMeasuredVtl2Config {
    /// Magic value for the measured config, which is "OHCLVTL2".
    pub const MAGIC: u64 = 0x4F48434C56544C32;
}

/// Byte offset of the inline `ProductPolicy` body within the
/// measured VTL2 config region.
pub const PRODUCT_POLICY_INLINE_OFFSET: usize = size_of::<ParavisorMeasuredVtl2Config>();

/// Maximum byte size of an inline `ProductPolicy` body.
pub const PRODUCT_POLICY_MAX_SIZE_BYTES: usize =
    (PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES as usize) * (HV_PAGE_SIZE as usize)
        - PRODUCT_POLICY_INLINE_OFFSET;

/// Measured byte ranges for a matching initrd and raw custom kexec binary.
///
/// Optionally stored after the inline product policy at the offset returned by
/// [`kexec_payload_descriptor_offset`]. Sizes exclude page padding. Bases are
/// guest physical addresses in the IGVM image, before relocation.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct KexecPayloadDescriptor {
    /// Magic value. Must be [`Self::MAGIC`].
    pub magic: u64,
    /// Layout version. [`Self::VERSION`] for this layout, or
    /// [`KexecPayloadDescriptorV2::VERSION`] when followed by sidecar fields.
    pub version: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// Guest physical base address of the matching initrd.
    pub initrd_base: u64,
    /// Exact initrd size in bytes.
    pub initrd_size: u64,
    /// Guest physical base address of the raw custom binary.
    pub custom_binary_base: u64,
    /// Exact custom binary size in bytes.
    pub custom_binary_size: u64,
}

impl KexecPayloadDescriptor {
    /// Magic value with little-endian bytes `OHCLKEX1`.
    pub const MAGIC: u64 = u64::from_le_bytes(*b"OHCLKEX1");
    /// Original descriptor layout version.
    pub const VERSION: u32 = 1;
}

/// Kexec payload descriptor with an optional raw sidecar ELF from the same build.
///
/// The common prefix retains the V1 magic and field offsets. Both sidecar fields
/// must be zero when absent. A present payload uses the exact file size and its
/// pre-relocation IGVM GPA, not the running sidecar's memory range.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct KexecPayloadDescriptorV2 {
    /// Common descriptor fields, with version set to [`Self::VERSION`].
    pub common: KexecPayloadDescriptor,
    /// Guest physical base address of the raw sidecar ELF, or zero.
    pub sidecar_base: u64,
    /// Exact sidecar ELF file size in bytes, or zero.
    pub sidecar_size: u64,
}

impl KexecPayloadDescriptorV2 {
    /// Descriptor layout version with a raw sidecar payload.
    pub const VERSION: u32 = 2;
}

/// Kexec components including the boot shim implementing the kexec entry ABI.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct KexecPayloadDescriptorV3 {
    /// V2 prefix with its common version set to [`Self::VERSION`].
    pub common: KexecPayloadDescriptorV2,
    /// Pre-relocation GPA of the exact raw boot-shim ELF file.
    pub bootstrap_base: u64,
    /// Exact raw boot-shim file size. Sidecar and bootstrap must both be present.
    pub bootstrap_size: u64,
}

impl KexecPayloadDescriptorV3 {
    /// Descriptor version carrying a kexec boot shim.
    pub const VERSION: u32 = 3;
}

/// Kexec components plus the measured pages the kexec boot shim needs to
/// rebuild the kernel command line and device tree as a host-driven restart
/// would.
#[repr(C)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable, KnownLayout, FromBytes)]
pub struct KexecPayloadDescriptorV4 {
    /// V3 prefix with its common version set to [`Self::VERSION`].
    pub common: KexecPayloadDescriptorV3,
    /// Pre-relocation GPA of the measured [`ParavisorCommandLine`] page.
    pub command_line_base: u64,
    /// Pre-relocation GPA of the boot shim parameters page
    /// ([`crate::shim::ShimParamsRaw`]).
    pub shim_params_base: u64,
}

impl KexecPayloadDescriptorV4 {
    /// Descriptor version carrying the boot shim's command line and parameters.
    pub const VERSION: u32 = 4;
}

/// Returns the eight-byte-aligned offset after the product policy, provided the
/// entire V1 descriptor fits in the measured VTL2 config region.
pub fn kexec_payload_descriptor_offset(product_policy_size: u32) -> Option<usize> {
    kexec_payload_descriptor_offset_for_version(
        product_policy_size,
        KexecPayloadDescriptor::VERSION,
    )
}

/// Returns the descriptor offset if its supported version fits after the policy.
pub fn kexec_payload_descriptor_offset_for_version(
    product_policy_size: u32,
    version: u32,
) -> Option<usize> {
    let descriptor_size = match version {
        KexecPayloadDescriptor::VERSION => size_of::<KexecPayloadDescriptor>(),
        KexecPayloadDescriptorV2::VERSION => size_of::<KexecPayloadDescriptorV2>(),
        KexecPayloadDescriptorV3::VERSION => size_of::<KexecPayloadDescriptorV3>(),
        KexecPayloadDescriptorV4::VERSION => size_of::<KexecPayloadDescriptorV4>(),
        _ => return None,
    };
    let policy_end =
        PRODUCT_POLICY_INLINE_OFFSET.checked_add(usize::try_from(product_policy_size).ok()?)?;
    let offset = policy_end.checked_add(7)? & !7;
    let end = offset.checked_add(descriptor_size)?;
    let region_size =
        (PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES as usize).checked_mul(HV_PAGE_SIZE as usize)?;
    (end <= region_size).then_some(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_with_tracing::test;
    // ---------------------------------------------------------------
    // ParavisorMeasuredVtl2Config: struct layout
    // ---------------------------------------------------------------

    #[test]
    fn measured_vtl2_config_field_offsets() {
        let cfg = ParavisorMeasuredVtl2Config {
            magic: 0x1122_3344_5566_7788,
            vtom_offset_bit: 0x99,
            padding: [0; 7],
            product_policy_size: 0xABCDu32,
            reserved: [0; 4],
        };
        let bytes = cfg.as_bytes();
        assert_eq!(&bytes[0..8], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(bytes[8], 0x99);
        assert_eq!(&bytes[9..16], &[0u8; 7]);
        assert_eq!(&bytes[16..20], &0xABCDu32.to_le_bytes());
        assert_eq!(&bytes[20..24], &[0u8; 4]);
        assert_eq!(bytes.len(), 24);
    }

    #[test]
    fn measured_vtl2_config_round_trips() {
        let cfg = ParavisorMeasuredVtl2Config {
            magic: ParavisorMeasuredVtl2Config::MAGIC,
            vtom_offset_bit: 47,
            padding: [0; 7],
            product_policy_size: 256,
            reserved: [0; 4],
        };
        let bytes = cfg.as_bytes().to_vec();
        let (decoded, rest) = ParavisorMeasuredVtl2Config::ref_from_prefix(&bytes).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.magic, ParavisorMeasuredVtl2Config::MAGIC);
        assert_eq!(decoded.vtom_offset_bit, 47);
        assert_eq!(decoded.product_policy_size, 256);
    }

    #[test]
    fn pre_feature_zeroed_page_decodes_as_absent() {
        // Pre-feature builders wrote only the 16-byte head; the trailing
        // zeros must decode as `product_policy_size == 0`.
        let mut page = [0u8; HV_PAGE_SIZE as usize];
        page[0..8].copy_from_slice(&ParavisorMeasuredVtl2Config::MAGIC.to_le_bytes());
        page[8] = 17;
        let (decoded, _rest) = ParavisorMeasuredVtl2Config::ref_from_prefix(&page).unwrap();
        assert_eq!(decoded.magic, ParavisorMeasuredVtl2Config::MAGIC);
        assert_eq!(decoded.vtom_offset_bit, 17);
        assert_eq!(decoded.product_policy_size, 0);
    }

    #[test]
    fn kexec_payload_descriptor_layout() {
        assert_eq!(PRODUCT_POLICY_INLINE_OFFSET, 24);
        assert_eq!(PRODUCT_POLICY_MAX_SIZE_BYTES, 4072);
        assert_eq!(size_of::<KexecPayloadDescriptor>(), 48);
        assert_eq!(align_of::<KexecPayloadDescriptor>(), 8);
        assert_eq!(core::mem::offset_of!(KexecPayloadDescriptor, magic), 0);
        assert_eq!(core::mem::offset_of!(KexecPayloadDescriptor, version), 8);
        assert_eq!(core::mem::offset_of!(KexecPayloadDescriptor, reserved), 12);
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptor, initrd_base),
            16
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptor, initrd_size),
            24
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptor, custom_binary_base),
            32
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptor, custom_binary_size),
            40
        );
        assert_ne!(
            KexecPayloadDescriptor::MAGIC,
            ParavisorMeasuredVtl2Config::MAGIC
        );
        assert_eq!(KexecPayloadDescriptor::MAGIC.to_le_bytes(), *b"OHCLKEX1");
        assert_eq!(KexecPayloadDescriptor::VERSION, 1);
    }

    #[test]
    fn kexec_payload_descriptor_offset_bounds() {
        assert_eq!(kexec_payload_descriptor_offset(0), Some(24));
        for policy_size in 1..=8 {
            assert_eq!(kexec_payload_descriptor_offset(policy_size), Some(32));
        }
        assert_eq!(kexec_payload_descriptor_offset(9), Some(40));
        assert_eq!(kexec_payload_descriptor_offset(4024), Some(4048));
        assert_eq!(kexec_payload_descriptor_offset(4025), None);
        assert_eq!(kexec_payload_descriptor_offset(4072), None);
        assert_eq!(kexec_payload_descriptor_offset(u32::MAX), None);
    }

    #[test]
    fn kexec_payload_descriptor_v2_layout() {
        assert_eq!(size_of::<KexecPayloadDescriptorV2>(), 64);
        assert_eq!(align_of::<KexecPayloadDescriptorV2>(), 8);
        assert_eq!(core::mem::offset_of!(KexecPayloadDescriptorV2, common), 0);
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV2, sidecar_base),
            48
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV2, sidecar_size),
            56
        );
        let descriptor = KexecPayloadDescriptorV2 {
            common: KexecPayloadDescriptor {
                magic: KexecPayloadDescriptor::MAGIC,
                version: KexecPayloadDescriptorV2::VERSION,
                reserved: 0,
                initrd_base: 0x1000,
                initrd_size: 23,
                custom_binary_base: 0x2000,
                custom_binary_size: 47,
            },
            sidecar_base: 0x3000,
            sidecar_size: 61,
        };
        let (common, remaining) =
            KexecPayloadDescriptor::read_from_prefix(descriptor.as_bytes()).unwrap();
        assert_eq!(common.as_bytes(), descriptor.common.as_bytes());
        assert_eq!(remaining.len(), 16);
        let decoded = KexecPayloadDescriptorV2::read_from_bytes(descriptor.as_bytes()).unwrap();
        assert_eq!(decoded.sidecar_base, 0x3000);
        assert_eq!(decoded.sidecar_size, 61);
    }

    #[test]
    fn kexec_payload_descriptor_versioned_offset_bounds() {
        for version in [
            KexecPayloadDescriptor::VERSION,
            KexecPayloadDescriptorV2::VERSION,
        ] {
            assert_eq!(
                kexec_payload_descriptor_offset_for_version(0, version),
                Some(24)
            );
            assert_eq!(
                kexec_payload_descriptor_offset_for_version(1, version),
                Some(32)
            );
            assert_eq!(
                kexec_payload_descriptor_offset_for_version(u32::MAX, version),
                None
            );
        }
        assert_eq!(
            kexec_payload_descriptor_offset_for_version(4008, 2),
            Some(4032)
        );
        assert_eq!(kexec_payload_descriptor_offset_for_version(4009, 2), None);
        assert_eq!(
            kexec_payload_descriptor_offset_for_version(4024, 1),
            Some(4048)
        );
        assert_eq!(kexec_payload_descriptor_offset_for_version(0, 0), None);
        assert_eq!(kexec_payload_descriptor_offset_for_version(0, 5), None);
    }

    #[test]
    fn kexec_payload_descriptor_v3_layout() {
        assert_eq!(size_of::<KexecPayloadDescriptorV3>(), 80);
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV3, bootstrap_base),
            64
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV3, bootstrap_size),
            72
        );
        assert_eq!(kexec_payload_descriptor_offset_for_version(0, 3), Some(24));
        assert_eq!(
            kexec_payload_descriptor_offset_for_version(3992, 3),
            Some(4016)
        );
        assert_eq!(kexec_payload_descriptor_offset_for_version(3993, 3), None);
    }

    #[test]
    fn kexec_payload_descriptor_v4_layout() {
        assert_eq!(size_of::<KexecPayloadDescriptorV4>(), 96);
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV4, command_line_base),
            80
        );
        assert_eq!(
            core::mem::offset_of!(KexecPayloadDescriptorV4, shim_params_base),
            88
        );
        assert_eq!(
            kexec_payload_descriptor_offset_for_version(3976, 4),
            Some(4000)
        );
        assert_eq!(kexec_payload_descriptor_offset_for_version(3977, 4), None);
    }
}

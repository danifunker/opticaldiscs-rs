//! Disc image format and filesystem auto-detection.
//!
//! The main entry point is [`DiscImageInfo::open`], which determines both the
//! container format and the on-disc filesystem from a file path, returning a
//! populated [`DiscImageInfo`] without the caller needing to know the internals.
//!
//! ## Detection strategy
//!
//! [`detect_format`] first checks the file extension (fast path), then reads a
//! few bytes of the file for magic-byte confirmation when the extension is absent
//! or ambiguous:
//!
//! - **CHD**: first 8 bytes are `MComprHD`
//! - **ISO 9660**: bytes 32769–32773 are `CD001`
//!
//! [`detect_filesystem`] probes the disc content and returns the filesystem type:
//!
//! - Phase 2: ISO container + ISO 9660 / HFS filesystem probe
//! - Phase 3: BIN/CUE container support added
//! - Phase 4: CHD container support added
//! - Phase 6: magic-byte format detection; `toc` field (feature = `"toc"`)

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::apm::find_hfs_partition_offset;
use crate::bincue::parse_cue_tracks;
#[cfg(feature = "chd")]
use crate::chd::open_chd;
use crate::efs::{EfsSuperblock, EFS_BLOCKSIZE, EFS_MAGIC_NEW, EFS_MAGIC_OLD};
use crate::error::{OpticaldiscsError, Result};
use crate::formats::{DiscFormat, FilesystemType};
use crate::hfs::MasterDirectoryBlock;
use crate::hfsplus::{extract_volume_name_from_catalog, HfsPlusVolumeHeader};
use crate::iso9660::PrimaryVolumeDescriptor;
#[cfg(feature = "chd")]
use crate::sector_reader::ChdSectorReader;
use crate::sector_reader::{BinCueSectorReader, IsoSectorReader, SectorReader};
use crate::sgi::{SgiVolumeHeader, SGI_VOLHDR_MAGIC};

/// CHD magic bytes at offset 0.
const CHD_MAGIC: &[u8; 8] = b"MComprHD";

/// Byte offset of the ISO 9660 identifier within the PVD sector.
///
/// = sector 16 × 2048 + 1 (the `CD001` identifier starts at byte 1 of the PVD).
const ISO_MAGIC_OFFSET: u64 = 16 * 2048 + 1;

// ── Public format-detection API ───────────────────────────────────────────────

/// Detect the disc image format for `path`.
///
/// Tries the file extension first (fast path, no I/O).  If the extension is
/// absent or unrecognised the file is opened and magic bytes are checked:
///
/// - **CHD**: first 8 bytes are `MComprHD`
/// - **ISO 9660**: bytes 32769–32773 are `CD001`
///
/// # Errors
///
/// Returns [`OpticaldiscsError::UnsupportedFormat`] if neither the extension
/// nor any magic-byte signature matches, or [`OpticaldiscsError::Io`] if the
/// file cannot be opened.
pub fn detect_format(path: &Path) -> Result<DiscFormat> {
    // Fast path: extension-based detection (no file I/O required).
    if let Some(fmt) = DiscFormat::from_path(path) {
        return Ok(fmt);
    }

    // Slow path: magic bytes.
    let mut file = std::fs::File::open(path).map_err(OpticaldiscsError::Io)?;

    // CHD: 8-byte magic "MComprHD" at offset 0.
    let mut magic = [0u8; 8];
    if file.read_exact(&mut magic).is_ok() && &magic == CHD_MAGIC {
        return Ok(DiscFormat::Chd);
    }

    // ISO 9660: "CD001" at byte 32769 (offset 1 in the PVD at sector 16).
    if file.seek(SeekFrom::Start(ISO_MAGIC_OFFSET)).is_ok() {
        let mut id = [0u8; 5];
        if file.read_exact(&mut id).is_ok() && &id == b"CD001" {
            return Ok(DiscFormat::Iso);
        }
    }

    Err(OpticaldiscsError::UnsupportedFormat(format!(
        "unrecognised format: {}",
        path.display()
    )))
}

// ── Public filesystem-detection API ──────────────────────────────────────────

/// Determine the filesystem type from a disc sector reader.
///
/// Checks (in order):
/// 1. ISO 9660 PVD at sector 16
/// 2. HFS MDB signature (`0x4244` = `"BD"`) at byte 1024
/// 3. HFS+ volume header signature (`0x482B` = `"H+"` / `0x4858` = `"HX"`) at byte 1024
/// 4. Apple Partition Map DDM signature (`0x4552` = `"ER"`) at byte 0
///
/// Returns [`FilesystemType::Unknown`] if no recognisable filesystem is found.
pub fn detect_filesystem(reader: &mut dyn SectorReader) -> Result<FilesystemType> {
    probe_filesystem(reader).map(|(fs, _pvd)| fs)
}

// ── DiscImageInfo ─────────────────────────────────────────────────────────────

/// A filesystem that shares a data track with the disc's primary filesystem.
///
/// Hybrid Mac/PC discs carry two directory trees over one data region: an
/// ISO 9660 volume (the PC side) plus an `Apple_HFS` / `Apple_HFS+` partition
/// (the Mac side), separated by an Apple Partition Map rather than by disc
/// sessions. Only one filesystem can be the [`DiscImageInfo::filesystem`]
/// primary, so the co-resident one is recorded here and can be opened with
/// [`crate::browse::open_hybrid_filesystem`].
#[derive(Debug, Clone)]
pub struct HybridFilesystem {
    /// [`FilesystemType::Hfs`] or [`FilesystemType::HfsPlus`].
    pub filesystem: FilesystemType,
    /// Volume name read from the MDB / volume header, if legible.
    pub volume_label: Option<String>,
    /// Byte offset of the partition within the (cooked) data track — the raw
    /// APM `start_block * 512`. Feed it to [`resolve_apple_hfs`] /
    /// `HfsFilesystem::new` exactly as [`crate::browse::open_disc_filesystem`]
    /// does for a primary HFS.
    pub partition_offset: u64,
}

/// All available information about a disc image, obtained without full parsing.
///
/// Use [`DiscImageInfo::open`] to create one from a file path.
#[derive(Debug)]
pub struct DiscImageInfo {
    /// Path to the disc image file (or to the `.cue` file for BIN/CUE).
    pub path: PathBuf,
    /// Detected container format.
    pub format: DiscFormat,
    /// Detected on-disc filesystem (the primary one, chosen by probe order).
    pub filesystem: FilesystemType,
    /// Additional filesystems co-resident on the same data track. Empty for the
    /// common single-filesystem disc; on a hybrid Mac/PC disc this holds the
    /// `Apple_HFS` side that the primary [`filesystem`](Self::filesystem) (an
    /// ISO 9660 volume) hides. See [`HybridFilesystem`].
    pub hybrid_filesystems: Vec<HybridFilesystem>,
    /// The filesystems of the data tracks after the first, in track order. A BeOS install CD
    /// carries its x86 and PowerPC BFS volumes this way, after the ISO 9660 / HFS track 1. Open
    /// one with [`open_track_reader`](Self::open_track_reader). Filled for BIN/CUE, CloneCD and
    /// CD CHDs; empty when the disc has one data track.
    pub track_filesystems: Vec<TrackFilesystem>,
    /// Volume label extracted from the filesystem, if available.
    pub volume_label: Option<String>,
    /// Capacity of the physical medium in bytes, when known.
    ///
    /// Populated by [`DiscImageInfo::open_physical`] from the drive's reported
    /// block count. `None` for an image file, whose size is just the file's.
    pub media_size_bytes: Option<u64>,
    /// Parsed ISO 9660 Primary Volume Descriptor, if present.
    pub pvd: Option<PrimaryVolumeDescriptor>,
    /// HFS Master Directory Block, if the disc is an HFS volume.
    pub hfs_mdb: Option<MasterDirectoryBlock>,
    /// HFS+ Volume Header, if the disc is an HFS+ volume.
    pub hfsplus_header: Option<HfsPlusVolumeHeader>,
    /// SGI Volume Header, if present (IRIX install/distribution CDs).
    pub sgi_header: Option<SgiVolumeHeader>,
    /// Byte offset of the EFS partition within the disc, if the filesystem
    /// is EFS. Used by browsers to locate the superblock and inodes.
    pub efs_partition_offset: Option<u64>,
    /// Video-game console identity, if the disc is a recognized game disc.
    ///
    /// Populated by [`crate::gameid::detect_game_disc`]; `None` for
    /// non-game discs (or game consoles this crate does not yet recognize).
    pub game: Option<crate::gameid::GameDiscInfo>,
    /// El Torito boot catalog, if the disc is a bootable CD.
    ///
    /// Populated by [`crate::el_torito::detect`] during `open`; `None` when the
    /// disc carries no (or a malformed) El Torito boot catalog. Detection is
    /// lenient: a bad catalog leaves this `None` rather than failing the open.
    pub el_torito: Option<crate::el_torito::ElTorito>,
    /// Every track on the disc, in track-number order.
    ///
    /// Populated for BIN/CUE, CloneCD and CHD, so a caller can report
    /// "1 data + 12 audio" rather than describing only the data track that
    /// [`filesystem`](Self::filesystem) came from.
    ///
    /// Empty for the single-track containers that have no track table at all
    /// (plain ISO, CSO, gzip, Nintendo, and DVD CHDs), and — for now — for Nero,
    /// Alcohol, DiscJuggler and DAEMON Tools, whose parsers resolve each track's
    /// position within the *file* but not its address on the disc.
    ///
    /// See [`is_audio_only`](Self::is_audio_only) for the no-data-track case.
    pub tracks: Vec<crate::track::DiscTrack>,
    /// Disc Table of Contents, if the format provides track metadata.
    ///
    /// Present for BIN/CUE and CHD images; `None` for plain ISO files.
    /// Requires the `toc` feature.
    #[cfg(feature = "toc")]
    pub toc: Option<crate::toc::DiscTOC>,
}

impl DiscImageInfo {
    /// Open and probe a disc image at `path`.
    ///
    /// Determines the container format using [`detect_format`] (extension +
    /// magic bytes), opens the appropriate sector reader, and probes the disc
    /// for filesystem type and volume label.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened, the format is not
    /// recognised, or the disc contains no identifiable filesystem.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let format = detect_format(path)?;

        match format {
            // A raw GameCube/Wii dump often carries a plain `.iso` extension, so
            // try the Nintendo path first and fall back to ISO 9660.
            DiscFormat::Iso => match Self::probe_nintendo(path) {
                Some(info) => Ok(info),
                None => Self::probe_iso(path),
            },
            DiscFormat::BinCue => Self::probe_bincue(path),
            DiscFormat::Chd => Self::probe_chd(path),
            DiscFormat::Nintendo => Self::probe_nintendo(path).ok_or_else(|| {
                OpticaldiscsError::UnsupportedFormat(format!(
                    "not a recognisable GameCube/Wii image: {}",
                    path.display()
                ))
            }),
            DiscFormat::Gdi => Self::probe_gdi(path),
            DiscFormat::Cso => Self::probe_cso(path),
            DiscFormat::Gz => Self::probe_gz(path),
            DiscFormat::CloneCd => Self::probe_ccd(path),
            DiscFormat::Nrg => Self::probe_nrg(path),
            DiscFormat::MdsMdf => Self::probe_mds(path),
            DiscFormat::DiscJuggler => Self::probe_discjuggler(path),
            DiscFormat::Mdx => Self::probe_mdx(path),
        }
    }

    /// True when the disc is pure CD-DA: it has tracks, and every one is audio.
    ///
    /// Such a disc carries no filesystem *by definition*, so
    /// [`filesystem`](Self::filesystem) is [`FilesystemType::None`] and
    /// [`open`](Self::open) succeeds — an audio CD is a valid disc, not a
    /// failed data one. Browsing it still fails, because there is nothing to
    /// browse. Returns false for a container with no track table.
    ///
    /// ```no_run
    /// use opticaldiscs::detect::DiscImageInfo;
    ///
    /// let info = DiscImageInfo::open("album.cue")?;
    /// if info.is_audio_only() {
    ///     println!("{} audio tracks, no filesystem", info.tracks.len());
    /// }
    /// # Ok::<(), opticaldiscs::OpticaldiscsError>(())
    /// ```
    pub fn is_audio_only(&self) -> bool {
        !self.tracks.is_empty() && self.tracks.iter().all(|t| t.is_audio())
    }

    /// Describe a disc whose track table holds no data track.
    ///
    /// Everything a filesystem probe would have filled in stays empty; the track
    /// list and (with the `toc` feature) the TOC are all there is to report, and
    /// for an audio CD they are all a caller wants.
    fn audio_only(
        path: &Path,
        format: DiscFormat,
        tracks: Vec<crate::track::DiscTrack>,
        #[cfg(feature = "toc")] toc: Option<crate::toc::DiscTOC>,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            format,
            filesystem: FilesystemType::None,
            hybrid_filesystems: Vec::new(),
            track_filesystems: Vec::new(),
            volume_label: None,
            media_size_bytes: None,
            pvd: None,
            hfs_mdb: None,
            hfsplus_header: None,
            sgi_header: None,
            efs_partition_offset: None,
            game: None,
            el_torito: None,
            tracks,
            #[cfg(feature = "toc")]
            toc,
        }
    }

    /// Probe a DAEMON Tools (`.mdx`) image via its first data track.
    #[cfg(feature = "mdx")]
    fn probe_mdx(path: &Path) -> Result<Self> {
        let tracks = crate::mdx::parse_mdx(path)?;
        let data = tracks
            .iter()
            .find(|t| t.is_data)
            .ok_or(OpticaldiscsError::NoDataTrack)?;
        let mut reader = crate::mdx::MdxSectorReader::open(data)?;
        Self::build(
            path,
            DiscFormat::Mdx,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Without the `mdx` feature, `.mdx` files are recognised but not browsable.
    #[cfg(not(feature = "mdx"))]
    fn probe_mdx(path: &Path) -> Result<Self> {
        Err(OpticaldiscsError::UnsupportedFormat(format!(
            "MDX support was not compiled in (rebuild with `--features mdx`): {}",
            path.display()
        )))
    }

    /// Probe a GameCube or Wii disc image via `nod`. Returns `None` when `path`
    /// is not a recognizable Nintendo disc (e.g. a plain data ISO).
    fn probe_nintendo(path: &Path) -> Option<Self> {
        let (filesystem, game) = crate::browse::nod_fs::probe_nintendo(path)?;
        Some(Self {
            path: path.to_path_buf(),
            format: DiscFormat::Nintendo,
            filesystem,
            hybrid_filesystems: Vec::new(),
            track_filesystems: Vec::new(),
            volume_label: game.title.clone(),
            media_size_bytes: None,
            pvd: None,
            hfs_mdb: None,
            hfsplus_header: None,
            sgi_header: None,
            efs_partition_offset: None,
            game: Some(game),
            el_torito: None,
            // A Nintendo disc image is one data area with no CD track table.
            tracks: Vec::new(),
            #[cfg(feature = "toc")]
            toc: None,
        })
    }

    /// Probe a `.cue` (or `.bin`) BIN/CUE image.
    ///
    /// When `path` points to a `.bin`, looks for a matching `.cue` in the same
    /// directory.  The CUE is parsed, the first data track is located, and the
    /// filesystem is probed through `BinCueSectorReader`.
    fn build(
        path: &Path,
        format: DiscFormat,
        reader: &mut dyn SectorReader,
        #[cfg(feature = "toc")] toc: Option<crate::toc::DiscTOC>,
    ) -> Result<Self> {
        // gzip is a sequential-access container: prefer the ISO 9660 bridge tree
        // so browsing never reads the UDF anchor at the end of the disc, and
        // avoid deep file-content reads during game identification (a PS2 boot
        // file can sit near the end of the image). Both would otherwise force a
        // full decompression.
        let prefer_iso = matches!(format, DiscFormat::Gz);
        let (mut filesystem, pvd) = probe_filesystem_opts(reader, prefer_iso)?;
        let (hfs_mdb, hfsplus_header, hfs_volume_label) = probe_hfs_detail(reader, filesystem);
        // Hybrid Mac/PC discs: an ISO 9660 primary can hide an Apple_HFS
        // partition on the same track. Probe the APM regardless of the primary
        // so both trees are discoverable.
        let hybrid_filesystems = detect_hybrid_filesystems(reader, filesystem);
        let sgi = probe_sgi_detail(reader);
        if filesystem == FilesystemType::Unknown {
            if let Some(fs) = sgi.filesystem {
                filesystem = fs;
            }
        }
        let mut volume_label = pvd
            .as_ref()
            .map(|p| p.volume_id.clone())
            .or(hfs_volume_label)
            .or(sgi.volume_label);
        if volume_label.is_none() && filesystem == FilesystemType::Cdi {
            volume_label = crate::browse::cdi::read_volume_id(reader);
        }
        if volume_label.is_none() && filesystem == FilesystemType::Opera {
            volume_label = crate::browse::opera::read_label(reader);
        }
        // UDF carries its name in the Logical Volume Descriptor, not a PVD. A
        // DVD-Video / Blu-ray disc probes as UDF, so without this it reported no
        // volume label at all even though browsing showed the name.
        if volume_label.is_none() && filesystem == FilesystemType::Udf {
            volume_label = crate::browse::udf::read_label(reader);
        }

        let game = crate::gameid::detect_game_disc_opts(reader, pvd.as_ref(), !prefer_iso);

        // El Torito boot catalog (bootable CDs). Lenient: never fails the open.
        let el_torito = crate::el_torito::detect(reader);

        Ok(Self {
            path: path.to_path_buf(),
            format,
            filesystem,
            hybrid_filesystems,
            track_filesystems: Vec::new(),
            volume_label,
            // Only a physical medium has a capacity distinct from its content;
            // `open_physical` fills this in after the probe.
            media_size_bytes: None,
            pvd,
            hfs_mdb,
            hfsplus_header,
            sgi_header: sgi.header,
            efs_partition_offset: sgi.efs_partition_offset,
            game,
            el_torito,
            // Filled in by the callers that parsed a track table.
            tracks: Vec::new(),
            #[cfg(feature = "toc")]
            toc,
        })
    }

    fn probe_bincue(path: &Path) -> Result<Self> {
        // Resolve the CUE path: accept either .cue or .bin as the entry point.
        let cue_path = if path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            == Some("bin".into())
        {
            // Try <stem>.cue next to the BIN
            let stem = path.file_stem().unwrap_or_default();
            let cue = path.with_file_name(format!("{}.cue", stem.to_string_lossy()));
            if cue.exists() {
                cue
            } else {
                return Err(OpticaldiscsError::NotFound(format!(
                    "no matching .cue found for {}",
                    path.display()
                )));
            }
        } else {
            path.to_path_buf()
        };

        let tracks = parse_cue_tracks(&cue_path)?;
        Self::from_bin_tracks(path, DiscFormat::BinCue, &tracks)
    }

    /// Probe a CloneCD (`.ccd`/`.img`) image via its first data track.
    fn probe_ccd(path: &Path) -> Result<Self> {
        let tracks = crate::ccd::parse_ccd(path)?;
        Self::from_bin_tracks(path, DiscFormat::CloneCd, &tracks)
    }

    /// Probe the first data track of a CUE- or CCD-described disc.
    ///
    /// A disc with no data track is not an error: a pure CD-DA disc has none by
    /// definition, so it is described through [`audio_only`](Self::audio_only)
    /// instead of failing the open.
    fn from_bin_tracks(
        path: &Path,
        format: DiscFormat,
        tracks: &[crate::bincue::BinTrack],
    ) -> Result<Self> {
        let disc_tracks = crate::bincue::disc_tracks(tracks);

        #[cfg(feature = "toc")]
        let toc = build_bincue_toc(tracks);

        // Clone the data track to release the borrow on `tracks` before use below.
        let Some(data_track) = tracks.iter().find(|t| t.is_data()).cloned() else {
            return Ok(Self::audio_only(
                path,
                format,
                disc_tracks,
                #[cfg(feature = "toc")]
                toc,
            ));
        };

        let mut reader = BinCueSectorReader::open(&data_track)?;

        let mut info = Self::build(
            path,
            format,
            &mut reader,
            #[cfg(feature = "toc")]
            toc,
        )?;
        info.tracks = disc_tracks;
        let spans = crate::bincue::absolute_track_spans(tracks).map(|s| s.0);
        for (i, t) in tracks.iter().enumerate() {
            if !t.is_data() || t.track_no == data_track.track_no {
                continue;
            }
            let frames = spans
                .as_ref()
                .and_then(|s| s.get(i))
                .map_or(t.frame_count, |s| s.length_frames);
            if let Ok(mut r) = BinCueSectorReader::open(t) {
                info.track_filesystems
                    .push(probe_track(&mut r, t.track_no, frames * 2048));
            }
        }
        Ok(info)
    }

    /// Probe a Nero (`.nrg`) image via its first data track.
    fn probe_nrg(path: &Path) -> Result<Self> {
        let tracks = crate::nrg::parse_nrg(path)?;
        let data = tracks
            .iter()
            .find(|t| t.is_data)
            .ok_or(OpticaldiscsError::NoDataTrack)?;
        let mut reader = BinCueSectorReader::with_layout(
            &data.data_path,
            data.file_byte_offset,
            data.physical_sector_size,
            data.data_offset,
        )?;
        Self::build(
            path,
            DiscFormat::Nrg,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe a DiscJuggler (`.cdi`) image via its game data track.
    ///
    /// Picks the **last** data track — for Dreamcast GD-ROM rips (the common
    /// case) that is the high-density game session; session 0 is a near-empty
    /// low-density stub. Its ISO 9660 volume is browsed through a
    /// [`crate::sector_reader::RebaseSectorReader`] keyed on the track's
    /// absolute `start_address`, which is 0 (pass-through) for a normal disc.
    fn probe_discjuggler(path: &Path) -> Result<Self> {
        let tracks = crate::discjuggler::parse_discjuggler(path)?;
        let data = tracks
            .iter()
            .rev()
            .find(|t| t.is_data)
            .ok_or(OpticaldiscsError::NoDataTrack)?;
        let inner = BinCueSectorReader::with_layout(
            &data.data_path,
            data.file_byte_offset,
            data.physical_sector_size,
            data.data_offset,
        )?;
        let mut reader =
            crate::sector_reader::RebaseSectorReader::new(Box::new(inner), data.base_lba);
        Self::build(
            path,
            DiscFormat::DiscJuggler,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe an Alcohol 120% (`.mds`/`.mdf`) image via its first data track.
    ///
    /// Accepts either the `.mds` descriptor or the `.mdf` data file (resolving
    /// the sibling `.mds` in the latter case).
    fn probe_mds(path: &Path) -> Result<Self> {
        let mds_path = crate::mds::resolve_mds_path(path)?;
        let tracks = crate::mds::parse_mds(&mds_path)?;
        let data = tracks
            .iter()
            .find(|t| t.is_data)
            .ok_or(OpticaldiscsError::NoDataTrack)?;
        let mut reader = BinCueSectorReader::with_layout(
            &data.data_path,
            data.file_byte_offset,
            data.physical_sector_size,
            data.data_offset,
        )?;
        Self::build(
            path,
            DiscFormat::MdsMdf,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe a Dreamcast `.gdi` disc, browsing its high-density game track.
    fn probe_gdi(path: &Path) -> Result<Self> {
        let mut reader = crate::gdi::open_gdi_hd_reader(path)?;
        Self::build(
            path,
            DiscFormat::Gdi,
            reader.as_mut(),
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe a plain `.iso` file.
    fn probe_iso(path: &Path) -> Result<Self> {
        let mut reader = IsoSectorReader::new(path)?;
        Self::build(
            path,
            DiscFormat::Iso,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe the disc currently loaded in a **physical drive**.
    ///
    /// [`DiscImageInfo::open`] is file-oriented: it sniffs a container format
    /// from the path's extension and magic bytes, then opens that file. Pointed
    /// at a drive it does the wrong thing — and on macOS it does not even get
    /// that far, because the buffered `/dev/diskN` node returns `EBUSY` while the
    /// disc is mounted.
    ///
    /// This opens the medium through [`crate::physical::PhysicalDisc`] instead
    /// (which reads the raw node, unaffected by the mount) and probes it as the
    /// flat run of 2048-byte cooked sectors that a data CD, **DVD or Blu-ray**
    /// actually is. There is no container to detect, so the format is reported
    /// as [`DiscFormat::Iso`] — a physical data disc and a plain `.iso` present
    /// byte-identically.
    ///
    /// `path` on the returned value is the device path that was opened.
    #[cfg(feature = "drives")]
    pub fn open_physical(device_path: impl AsRef<Path>) -> Result<Self> {
        let device_path = device_path.as_ref();
        let mut disc = crate::physical::PhysicalDisc::open(device_path)?;
        let media_size_bytes = disc.size_bytes();
        let mut info = Self::build(
            device_path,
            DiscFormat::Iso,
            &mut disc,
            #[cfg(feature = "toc")]
            None,
        )?;
        info.media_size_bytes = media_size_bytes;
        Ok(info)
    }

    /// Probe a PSP `.cso` (CISOv1) image: decompress on the fly and probe the
    /// underlying ISO 9660 volume.
    fn probe_cso(path: &Path) -> Result<Self> {
        let mut reader = crate::cso::CsoSectorReader::open(path)?;
        Self::build(
            path,
            DiscFormat::Cso,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe a `.gz` image: decompress on the fly and probe the underlying
    /// filesystem (typically a PS2 ISO 9660 volume).
    fn probe_gz(path: &Path) -> Result<Self> {
        let mut reader = crate::gz::GzSectorReader::open(path)?;
        Self::build(
            path,
            DiscFormat::Gz,
            &mut reader,
            #[cfg(feature = "toc")]
            None,
        )
    }

    /// Probe a `.chd` file.
    ///
    /// CHD is a container, so the media kind decides the reader (see
    /// [`crate::chd::chd_media`]):
    ///
    /// - **DVD** — a flat run of 2048-byte sectors, read through a
    ///   [`DvdChdSectorReader`]; no tracks, so no TOC.
    /// - **CD / GD-ROM** — CHT2 track metadata is parsed, the first data track
    ///   located, and the filesystem probed through a [`ChdSectorReader`].
    ///   Audio-only discs (no data track) return [`FilesystemType::None`].
    /// - **hard-disk / A/V** — not optical media; rejected as
    ///   [`OpticaldiscsError::UnsupportedFormat`].
    #[cfg(feature = "chd")]
    fn probe_chd(path: &Path) -> Result<Self> {
        // A DVD CHD has no track metadata at all, so it must be diverted before
        // `open_chd`, which exists to parse exactly that.
        if crate::chd::chd_media(path)? == crate::chd::ChdMedia::Dvd {
            let mut reader = crate::sector_reader::DvdChdSectorReader::open(path)?;
            return Self::build(
                path,
                DiscFormat::Chd,
                &mut reader,
                // No tracks on a DVD, so no TOC to build.
                #[cfg(feature = "toc")]
                None,
            );
        }

        let chd_info = open_chd(path)?;

        #[cfg(feature = "toc")]
        let toc = build_chd_toc(&chd_info.tracks);

        let disc_tracks = chd_disc_tracks(&chd_info.tracks);

        let data_track = match chd_info.find_first_data_track() {
            Some(track) => track.clone(),
            None => {
                // Audio-only disc — valid CHD, but no filesystem to probe
                return Ok(Self::audio_only(
                    path,
                    DiscFormat::Chd,
                    disc_tracks,
                    #[cfg(feature = "toc")]
                    toc,
                ));
            }
        };

        // Dreamcast GD-ROM: browse the high-density game track (track 3+ at
        // frame 45000) through a GdromSectorReader that rebases absolute LBAs.
        if chd_info.is_gdrom() {
            if let Some(hd) = chd_info.find_gdrom_hd_track() {
                let inner = ChdSectorReader::open(path, hd)?;
                let mut reader = crate::sector_reader::GdromSectorReader::new(Box::new(inner));
                let mut info = Self::build(
                    path,
                    DiscFormat::Chd,
                    &mut reader,
                    #[cfg(feature = "toc")]
                    toc,
                )?;
                info.tracks = disc_tracks;
                return Ok(info);
            }
        }

        let mut reader = ChdSectorReader::open(path, &data_track)?;
        let mut info = Self::build(
            path,
            DiscFormat::Chd,
            &mut reader,
            #[cfg(feature = "toc")]
            toc,
        )?;
        info.tracks = disc_tracks;
        for t in chd_info
            .tracks
            .iter()
            .filter(|t| t.is_data() && t.track_no != data_track.track_no)
        {
            if let Ok(mut r) = ChdSectorReader::open(path, t) {
                info.track_filesystems.push(probe_track(
                    &mut r,
                    t.track_no,
                    t.frames as u64 * 2048,
                ));
            }
        }
        Ok(info)
    }

    /// Without the `chd` feature, `.chd` files are recognised but not browsable.
    ///
    /// The container is still identified by [`detect_format`] (extension and
    /// `MComprHD` magic), so callers can report the format precisely; only the
    /// read path is missing. Check [`crate::chd::is_supported`] up front to
    /// avoid provoking this error.
    #[cfg(not(feature = "chd"))]
    fn probe_chd(path: &Path) -> Result<Self> {
        Err(OpticaldiscsError::UnsupportedFormat(format!(
            "CHD support was not compiled in (rebuild with `--features chd`): {}",
            path.display()
        )))
    }
}

/// One data track after the first, and what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFilesystem {
    /// 1-based track number.
    pub track: u32,
    /// What the track's sectors hold, or [`FilesystemType::Unknown`].
    pub filesystem: FilesystemType,
    /// The volume's name, when the filesystem carries one.
    pub volume_label: Option<String>,
    /// The track's length in cooked (2048-byte) bytes.
    pub bytes: u64,
}

/// What a data track holds, read through its own track-relative reader.
fn probe_track(reader: &mut dyn SectorReader, track: u32, bytes: u64) -> TrackFilesystem {
    let unknown = TrackFilesystem {
        track,
        filesystem: FilesystemType::Unknown,
        volume_label: None,
        bytes,
    };
    if let Some((fs, label)) = probe_bfs(reader) {
        return TrackFilesystem {
            filesystem: fs,
            volume_label: label,
            ..unknown
        };
    }
    match probe_filesystem_opts(reader, false) {
        Ok((fs, pvd)) if fs != FilesystemType::Unknown => {
            let label = pvd
                .map(|p| p.volume_id)
                .or_else(|| probe_hfs_detail(reader, fs).2);
            TrackFilesystem {
                filesystem: fs,
                volume_label: label,
                ..unknown
            }
        }
        _ => unknown,
    }
}

/// A BFS superblock at byte 512 (x86, behind a boot block) or 0 (PowerPC), either byte order:
/// `magic1` `'BFS1'` at +32, `fs_byte_order` `'BIGE'` at +36 in the volume's own order.
pub(crate) fn probe_bfs(reader: &mut dyn SectorReader) -> Option<(FilesystemType, Option<String>)> {
    let head = reader.read_bytes(0, 1024).ok()?;
    for at in [512usize, 0] {
        let sb = &head[at..at + 64];
        let (m, o) = (&sb[32..36], &sb[36..40]);
        let big = m == b"BFS1" && o == b"BIGE";
        let little = m == b"1SFB" && o == b"EGIB";
        if big || little {
            let name = sb[..32].split(|&b| b == 0).next().unwrap_or(&[]);
            let label = String::from_utf8_lossy(name).trim().to_string();
            return Some((FilesystemType::Bfs, (!label.is_empty()).then_some(label)));
        }
    }
    None
}

impl DiscImageInfo {
    /// A cooked-sector reader over data track `track` (1-based), track-relative: LBA 0 is the
    /// track's first sector. For BIN/CUE, CloneCD and CD CHDs.
    pub fn open_track_reader(&self, track: u32) -> Result<Box<dyn SectorReader>> {
        let missing = || OpticaldiscsError::UnsupportedFormat(format!("no data track {track}"));
        match self.format {
            DiscFormat::BinCue | DiscFormat::CloneCd => {
                let tracks = match self.format {
                    DiscFormat::CloneCd => crate::ccd::parse_ccd(&self.path)?,
                    _ => {
                        let cue = match self.path.extension().and_then(|e| e.to_str()) {
                            Some(e) if e.eq_ignore_ascii_case("cue") => self.path.clone(),
                            _ => self.path.with_extension("cue"),
                        };
                        parse_cue_tracks(&cue)?
                    }
                };
                let t = tracks
                    .iter()
                    .find(|t| t.track_no == track && t.is_data())
                    .ok_or_else(missing)?;
                Ok(Box::new(BinCueSectorReader::open(t)?))
            }
            #[cfg(feature = "chd")]
            DiscFormat::Chd => {
                let chd = open_chd(&self.path)?;
                let t = chd
                    .tracks
                    .iter()
                    .find(|t| t.track_no == track && t.is_data())
                    .ok_or_else(missing)?;
                Ok(Box::new(ChdSectorReader::open(&self.path, t)?))
            }
            _ => Err(missing()),
        }
    }
}

// ── Track-list helpers ────────────────────────────────────────────────────────

/// Describe CHD track metadata as [`DiscTrack`](crate::track::DiscTrack)s.
///
/// A CHD stores its tracks back to back, so `frame_offset` is already the
/// track's address on the disc — the same value [`build_chd_toc`] feeds the TOC.
#[cfg(feature = "chd")]
fn chd_disc_tracks(tracks: &[crate::chd::ChdTrack]) -> Vec<crate::track::DiscTrack> {
    use crate::bincue::TrackType;
    use crate::chd::ChdTrackType;

    tracks
        .iter()
        .map(|t| crate::track::DiscTrack {
            number: t.track_no,
            track_type: match &t.track_type {
                ChdTrackType::Audio => TrackType::Audio,
                ChdTrackType::Mode1Raw => TrackType::Mode1Raw,
                ChdTrackType::Mode1Cooked => TrackType::Mode1Cooked,
                ChdTrackType::Mode2Form2 => TrackType::Mode2Form2,
                // Mode 2 raw and form 1 are both 2352-byte sectors with user
                // data at 24. The only `Unknown` values MAME produces are
                // MODE2 and MODE2_FORM_MIX, which are that shape too.
                ChdTrackType::Mode2Raw | ChdTrackType::Mode2Form1 => TrackType::Mode2Form1,
                ChdTrackType::Unknown(_) if t.is_data() => TrackType::Mode2Form1,
                ChdTrackType::Unknown(_) => TrackType::Audio,
            },
            start_lba: t.frame_offset,
            length_sectors: t.frames as u64,
        })
        .collect()
}

// ── TOC helpers (feature = "toc") ─────────────────────────────────────────────

/// Build a [`DiscTOC`] from a BIN/CUE track list.
///
/// The absolute geometry comes from [`crate::bincue::absolute_track_spans`],
/// which resolves single-BIN and multi-FILE sheets alike; the lead-out is the
/// total frame count across every BIN file. Returns `None` if the track list is
/// empty or a BIN file size cannot be determined.
#[cfg(feature = "toc")]
fn build_bincue_toc(tracks: &[crate::bincue::BinTrack]) -> Option<crate::toc::DiscTOC> {
    use crate::toc::{DiscTOC, TrackInfo};

    let (spans, lead_out) = crate::bincue::absolute_track_spans(tracks)?;

    let track_infos: Vec<TrackInfo> = tracks
        .iter()
        .zip(&spans)
        .map(|(t, span)| TrackInfo {
            number: t.track_no as u8,
            offset: span.start_lba as u32,
            track_type: t.track_type.cue_label().to_string(),
        })
        .collect();

    DiscTOC::from_tracks(&track_infos, lead_out as u32)
}

/// Build a [`DiscTOC`] from CHD track metadata.
///
/// Uses each track's `frame_offset` directly (already a raw frame index from
/// the start of the disc data area).  The lead-out is the last track's offset
/// plus its frame count.  Returns `None` if the track list is empty.
///
/// Needs `chd` as well as `toc`: `probe_chd` is its only caller, and the track
/// list it consumes can only be produced by [`crate::chd::open_chd`].
#[cfg(all(feature = "toc", feature = "chd"))]
fn build_chd_toc(tracks: &[crate::chd::ChdTrack]) -> Option<crate::toc::DiscTOC> {
    use crate::toc::{DiscTOC, TrackInfo};

    if tracks.is_empty() {
        return None;
    }

    let track_infos: Vec<TrackInfo> = tracks
        .iter()
        .map(|t| TrackInfo {
            number: t.track_no as u8,
            offset: t.frame_offset as u32,
            track_type: format!("{:?}", t.track_type),
        })
        .collect();

    let last = tracks.last()?;
    let lead_out_raw = last.frame_offset as u32 + last.frames;

    DiscTOC::from_tracks(&track_infos, lead_out_raw)
}

// ── Internal filesystem probe ─────────────────────────────────────────────────

/// Resolve the actual filesystem variant at a given offset.
///
/// Given a byte offset (either 0 for non-APM images or the APM partition
/// offset), reads the signature at `offset + 1024` and determines the real
/// filesystem type and the byte offset to use for reading its header.
///
/// Three cases are handled:
/// - **Native HFS+** (`0x482B`/`0x4858` at offset+1024): returns
///   `(HfsPlus, offset)`.
/// - **Embedded HFS+** (HFS MDB `0x4244` wrapper with `drEmbedSigWord ==
///   0x482B`): computes the embedded volume's start from the MDB's
///   `drAlBlSt`, `drAlBlkSiz`, and `drEmbedExtent.startBlock` fields.
/// - **Pure HFS** (`0x4244`, no embedded HFS+): returns `(Hfs, offset)`.
pub(crate) fn resolve_apple_hfs(
    reader: &mut dyn SectorReader,
    partition_offset: u64,
) -> (FilesystemType, u64) {
    // Read 162 bytes: enough for the MDB signature, drAlBlkSiz (20),
    // drAlBlSt (28), drEmbedSigWord (124), and drEmbedExtent (126–127).
    let buf = match reader.read_bytes(partition_offset + 1024, 162) {
        Ok(b) => b,
        Err(_) => return (FilesystemType::Unknown, partition_offset),
    };
    let sig = u16::from_be_bytes([buf[0], buf[1]]);
    match sig {
        0x4244 => {
            // HFS MDB — check for embedded HFS+ (drEmbedSigWord at MDB offset 124)
            let embedded_sig = u16::from_be_bytes([buf[124], buf[125]]);
            if embedded_sig == 0x482B {
                // drAlBlkSiz  (allocation block size, bytes) at MDB offset 20 (u32 BE)
                // drAlBlSt    (first alloc block in 512-byte sectors) at MDB offset 28 (u16 BE)
                // drEmbedExtent.startBlock at MDB offset 126 (u16 BE)
                let block_size = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]) as u64;
                let first_alloc_block = u16::from_be_bytes([buf[28], buf[29]]) as u64;
                let embedded_start = u16::from_be_bytes([buf[126], buf[127]]) as u64;
                let hfsplus_offset =
                    partition_offset + first_alloc_block * 512 + embedded_start * block_size;
                (FilesystemType::HfsPlus, hfsplus_offset)
            } else {
                (FilesystemType::Hfs, partition_offset)
            }
        }
        // Native HFS+ or HFSX — volume header is directly at partition_offset + 1024
        0x482B | 0x4858 => (FilesystemType::HfsPlus, partition_offset),
        _ => (FilesystemType::Unknown, partition_offset),
    }
}

/// Parse HFS or HFS+ metadata structs and extract the volume label.
///
/// Called after `probe_filesystem` to fully read the MDB / volume header when
/// an HFS or HFS+ filesystem has been detected.  Returns
/// `(hfs_mdb, hfsplus_header, volume_label)`.
fn probe_hfs_detail(
    reader: &mut dyn SectorReader,
    filesystem: FilesystemType,
) -> (
    Option<MasterDirectoryBlock>,
    Option<HfsPlusVolumeHeader>,
    Option<String>,
) {
    // Use resolve_apple_hfs to get the correct offset — this handles both
    // native HFS+, embedded HFS+ (wrapper MDB), and pure HFS.
    let raw_offset = find_hfs_partition_offset(reader).unwrap_or(0);
    let (_resolved_fs, resolved_offset) = resolve_apple_hfs(reader, raw_offset);

    match filesystem {
        FilesystemType::Hfs => match MasterDirectoryBlock::read_from(reader, raw_offset) {
            Ok(mdb) => {
                let label = mdb.volume_name.clone();
                (Some(mdb), None, Some(label))
            }
            Err(_) => (None, None, None),
        },
        FilesystemType::HfsPlus => match HfsPlusVolumeHeader::read_from(reader, resolved_offset) {
            Ok(vh) => {
                let label = extract_volume_name_from_catalog(reader, resolved_offset)
                    .ok()
                    .flatten();
                (None, Some(vh), label)
            }
            Err(_) => (None, None, None),
        },
        _ => (None, None, None),
    }
}

/// Discover HFS / HFS+ partitions co-resident with the primary filesystem on a
/// hybrid Mac/PC disc, via the Apple Partition Map.
///
/// Returns the partitions the primary [`FilesystemType`] does *not* already
/// represent, each with its volume label read from the MDB / volume header.
/// The common case: an ISO 9660 primary plus one `Apple_HFS` partition (the Mac
/// side). A pure-HFS disc — where the APM's HFS partition *is* the primary —
/// yields an empty list, so the same partition is never reported twice.
///
/// Everything here reads through the same cooked [`SectorReader`] the primary
/// probe used, so APM `start_block * 512` offsets resolve correctly regardless
/// of the container's physical sector size.
fn detect_hybrid_filesystems(
    reader: &mut dyn SectorReader,
    primary: FilesystemType,
) -> Vec<HybridFilesystem> {
    let entries = match crate::apm::parse_partition_map(reader) {
        Ok(e) => e,
        Err(_) => return bare_hfs_beside_iso(reader, primary).into_iter().collect(),
    };

    let primary_is_hfs = matches!(primary, FilesystemType::Hfs | FilesystemType::HfsPlus);
    let mut primary_absorbed = false;
    let mut out = Vec::new();

    for entry in entries.iter().filter(|e| e.is_hfs()) {
        let raw_offset = entry.start_block as u64 * 512;
        let (fs, resolved_offset) = resolve_apple_hfs(reader, raw_offset);
        if !matches!(fs, FilesystemType::Hfs | FilesystemType::HfsPlus) {
            continue; // APM claimed HFS but no MDB/header there — skip
        }
        // Don't re-list the partition that already surfaced as the primary FS.
        if primary_is_hfs && !primary_absorbed {
            primary_absorbed = true;
            continue;
        }
        let volume_label = match fs {
            FilesystemType::Hfs => MasterDirectoryBlock::read_from(reader, raw_offset)
                .ok()
                .map(|mdb| mdb.volume_name),
            FilesystemType::HfsPlus => extract_volume_name_from_catalog(reader, resolved_offset)
                .ok()
                .flatten(),
            _ => None,
        };
        out.push(HybridFilesystem {
            filesystem: fs,
            volume_label,
            partition_offset: raw_offset,
        });
    }

    out
}

/// An HFS / HFS+ volume starting at byte 0 of an ISO 9660 track, with no partition map: its
/// header at byte 1024 sits in the ISO system area. The BeOS 5 CDs are made this way.
fn bare_hfs_beside_iso(
    reader: &mut dyn SectorReader,
    primary: FilesystemType,
) -> Option<HybridFilesystem> {
    if !matches!(
        primary,
        FilesystemType::Iso9660 | FilesystemType::Joliet | FilesystemType::HighSierra
    ) {
        return None;
    }
    let sig = reader.read_bytes(1024, 2).ok()?;
    if !matches!(
        u16::from_be_bytes([sig[0], sig[1]]),
        0x4244 | 0x482B | 0x4858
    ) {
        return None;
    }
    let (fs, resolved) = resolve_apple_hfs(reader, 0);
    let volume_label = match fs {
        FilesystemType::Hfs => MasterDirectoryBlock::read_from(reader, 0)
            .ok()
            .map(|m| m.volume_name),
        FilesystemType::HfsPlus => extract_volume_name_from_catalog(reader, resolved)
            .ok()
            .flatten(),
        _ => return None,
    };
    Some(HybridFilesystem {
        filesystem: fs,
        volume_label,
        partition_offset: 0,
    })
}

/// Probe for an SGI Volume Header and, if present, find the byte offset of
/// an EFS partition within the disc.
///
/// Returns `(sgi_header, efs_partition_offset, fs_type)`. The IRIX install
/// CDs label their data partition with type byte 5 (SYSV) rather than 7
/// (EFS), so we probe any non-wrapper partition for the EFS superblock magic
/// at `first*512 + 512` (sb+28 = `0x00072959` / `0x0007295A`) and accept the
/// first one that matches.
struct SgiProbe {
    header: Option<SgiVolumeHeader>,
    efs_partition_offset: Option<u64>,
    filesystem: Option<FilesystemType>,
    volume_label: Option<String>,
}

fn probe_sgi_detail(reader: &mut dyn SectorReader) -> SgiProbe {
    let empty = SgiProbe {
        header: None,
        efs_partition_offset: None,
        filesystem: None,
        volume_label: None,
    };
    let magic_bytes = match reader.read_bytes(0, 4) {
        Ok(b) => b,
        Err(_) => return empty,
    };
    let magic = u32::from_be_bytes([
        magic_bytes[0],
        magic_bytes[1],
        magic_bytes[2],
        magic_bytes[3],
    ]);
    if magic != SGI_VOLHDR_MAGIC {
        return empty;
    }

    let header = match SgiVolumeHeader::read_from(reader) {
        Ok(h) => h,
        Err(_) => return empty,
    };

    for entry in &header.partitions {
        if entry.is_empty() {
            continue;
        }
        if entry.partition_type().is_disk_wide_wrapper() {
            continue;
        }
        let byte_off = entry.start_offset();
        let sb_byte = byte_off + EFS_BLOCKSIZE;
        let sb = match reader.read_bytes(sb_byte, EFS_BLOCKSIZE as usize) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let sb_magic = u32::from_be_bytes([sb[28], sb[29], sb[30], sb[31]]);
        if sb_magic == EFS_MAGIC_OLD || sb_magic == EFS_MAGIC_NEW {
            // Extract the EFS volume label for DiscImageInfo.
            let label = EfsSuperblock::parse(&sb)
                .ok()
                .map(|s| s.label())
                .filter(|l| !l.is_empty());
            return SgiProbe {
                header: Some(header),
                efs_partition_offset: Some(byte_off),
                filesystem: Some(FilesystemType::Efs),
                volume_label: label,
            };
        }
    }

    SgiProbe {
        header: Some(header),
        efs_partition_offset: None,
        filesystem: None,
        volume_label: None,
    }
}

/// Probe the filesystem type and extract a PVD if present.
///
/// Checks (in order):
/// 1. ISO 9660 PVD at sector 16
/// 2. HFS/HFS+ signature at byte offset 1024 (sector 0, offset 1024)
pub(crate) fn probe_filesystem(
    reader: &mut dyn SectorReader,
) -> Result<(FilesystemType, Option<PrimaryVolumeDescriptor>)> {
    probe_filesystem_opts(reader, false)
}

/// Like [`probe_filesystem`], but when `prefer_iso` is set the ISO 9660 tree is
/// chosen ahead of UDF whenever a PVD is present.
///
/// UDF/ISO **bridge** discs (e.g. PlayStation 2) carry equivalent trees, but
/// UDF's Anchor Volume Descriptor lives at the *end* of the disc. On a
/// sequential-access container (a gzip stream), touching the end forces a full
/// decompression, so for those we browse the ISO 9660 bridge — whose structures
/// sit near the start — instead.
pub(crate) fn probe_filesystem_opts(
    reader: &mut dyn SectorReader,
    prefer_iso: bool,
) -> Result<(FilesystemType, Option<PrimaryVolumeDescriptor>)> {
    if prefer_iso {
        if let Ok(pvd) = PrimaryVolumeDescriptor::read_from(reader) {
            let fs = if pvd.high_sierra {
                FilesystemType::HighSierra
            } else {
                FilesystemType::Iso9660
            };
            return Ok((fs, Some(pvd)));
        }
    }

    // ── Try UDF first (a UDF/ISO bridge disc should present its UDF tree) ────
    if crate::browse::udf::detect_udf(reader) {
        return Ok((FilesystemType::Udf, None));
    }

    // ── Try CD-i (Green Book): "CD-I " identifier at sector 16, byte 1 ───────
    if crate::browse::cdi::detect_cdi(reader) {
        return Ok((FilesystemType::Cdi, None));
    }

    // ── Try 3DO Opera: volume header (rec type 1 + five 0x5A) at block 0 ─────
    if crate::browse::opera::detect_opera(reader) {
        return Ok((FilesystemType::Opera, None));
    }

    // ── Try Xbox / Xbox 360 XDVDFS (magic at a game-partition base + 0x10000) ─
    if crate::browse::xdvdfs::detect(reader).is_some() {
        return Ok((FilesystemType::Xdvdfs, None));
    }

    // ── Try ISO 9660 / High Sierra ──────────────────────────────────────────
    if let Ok(pvd) = PrimaryVolumeDescriptor::read_from(reader) {
        let fs = if pvd.high_sierra {
            FilesystemType::HighSierra
        } else {
            FilesystemType::Iso9660
        };
        return Ok((fs, Some(pvd)));
    }

    // ── Try HFS / HFS+ signature at byte 1024 ───────────────────────────────
    // HFS MDB and HFS+ Volume Header both sit at byte 1024.
    // Use resolve_apple_hfs to handle embedded HFS+ (HFS wrapper) correctly.
    if let Ok(sig_bytes) = reader.read_bytes(1024, 2) {
        let sig = u16::from_be_bytes([sig_bytes[0], sig_bytes[1]]);
        if sig == 0x4244 || sig == 0x482B || sig == 0x4858 {
            let (fs, _offset) = resolve_apple_hfs(reader, 0);
            if fs != FilesystemType::Unknown {
                return Ok((fs, None));
            }
        }
    }

    // ── Try Apple Partition Map (DDM signature "ER" = 0x4552) ───────────────
    // Parse the partition map to find the HFS partition byte offset, then
    // use resolve_apple_hfs to correctly identify native vs embedded HFS+.
    if let Ok(entries) = crate::apm::parse_partition_map(reader) {
        if let Some(partition) = entries.iter().find(|e| e.is_hfs()) {
            let offset = partition.start_block as u64 * 512;
            let (fs, _resolved_offset) = resolve_apple_hfs(reader, offset);
            if fs != FilesystemType::Unknown {
                return Ok((fs, None));
            }
        }
    }

    // ── Try UFS1 (BSD FFS) — Digital UNIX / Tru64, SunOS/Solaris CDs ─────────
    if crate::browse::ufs::detect_ufs(reader) {
        return Ok((FilesystemType::Ufs, None));
    }

    // ── Try VMS ODS-2 / Files-11 — OpenVMS discs ────────────────────────────
    if crate::browse::ods2::detect_ods2(reader) {
        return Ok((FilesystemType::Ods2, None));
    }

    // ── Try BFS — a BeOS disc whose first track is the BeOS volume ──────────
    if probe_bfs(reader).is_some() {
        return Ok((FilesystemType::Bfs, None));
    }

    Ok((FilesystemType::Unknown, None))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iso9660::{build_test_pvd_sector, PVD_SECTOR};
    use crate::sector_reader::SECTOR_SIZE;
    use std::io::{Cursor, Read, Seek, SeekFrom};

    struct CursorReader(Cursor<Vec<u8>>);
    impl SectorReader for CursorReader {
        fn read_sector(&mut self, lba: u64) -> Result<Vec<u8>> {
            self.0
                .seek(SeekFrom::Start(lba * SECTOR_SIZE))
                .map_err(OpticaldiscsError::Io)?;
            let mut buf = vec![0u8; SECTOR_SIZE as usize];
            self.0.read_exact(&mut buf).map_err(OpticaldiscsError::Io)?;
            Ok(buf)
        }
    }

    fn iso_image_with_label(label: &str) -> Vec<u8> {
        let sectors = PVD_SECTOR as usize + 2;
        let mut img = vec![0u8; sectors * SECTOR_SIZE as usize];
        let pvd = build_test_pvd_sector(label, 18, 2048);
        let off = PVD_SECTOR as usize * SECTOR_SIZE as usize;
        img[off..off + 2048].copy_from_slice(&pvd);
        img
    }

    /// A BFS superblock (`name`, then `'BFS1'` and `'BIGE'` in the volume's order) at `at`.
    fn bfs_track(at: usize, big: bool, name: &str) -> Vec<u8> {
        let mut img = vec![0u8; 4 * SECTOR_SIZE as usize];
        img[at..at + name.len()].copy_from_slice(name.as_bytes());
        let (m, o) = match big {
            true => (b"BFS1", b"BIGE"),
            false => (b"1SFB", b"EGIB"),
        };
        img[at + 32..at + 36].copy_from_slice(m);
        img[at + 36..at + 40].copy_from_slice(o);
        img
    }

    #[test]
    fn bfs_is_found_in_either_byte_order_at_512_or_0() {
        let mut x86 = CursorReader(Cursor::new(bfs_track(512, false, "BeOS x86")));
        assert_eq!(
            probe_bfs(&mut x86),
            Some((FilesystemType::Bfs, Some("BeOS x86".into())))
        );
        let mut ppc = CursorReader(Cursor::new(bfs_track(0, true, "BeOS 5 Pro Edition")));
        let t = probe_track(&mut ppc, 3, 4 * 2048);
        assert_eq!((t.track, t.filesystem), (3, FilesystemType::Bfs));
        assert_eq!(t.volume_label.as_deref(), Some("BeOS 5 Pro Edition"));
        let mut plain = CursorReader(Cursor::new(vec![0u8; 4 * SECTOR_SIZE as usize]));
        assert_eq!(probe_bfs(&mut plain), None);
    }

    #[test]
    fn a_bare_hfs_volume_beside_the_iso_is_a_hybrid_side() {
        let mut img = iso_image_with_label("BEOS");
        // An HFS MDB at byte 1024 with no partition map, as the BeOS 5 CDs carry it.
        img[1024..1026].copy_from_slice(&0x4244u16.to_be_bytes());
        img[1024 + 18..1024 + 20].copy_from_slice(&2048u32.to_be_bytes()[2..]);
        img[1024 + 20..1024 + 24].copy_from_slice(&2048u32.to_be_bytes());
        img[1024 + 36] = 4;
        img[1024 + 37..1024 + 41].copy_from_slice(b"BeOS");
        let mut r = CursorReader(Cursor::new(img));
        let hybrids = detect_hybrid_filesystems(&mut r, FilesystemType::Iso9660);
        assert_eq!(hybrids.len(), 1, "{hybrids:?}");
        assert_eq!(hybrids[0].filesystem, FilesystemType::Hfs);
        assert_eq!(hybrids[0].partition_offset, 0);
        assert_eq!(hybrids[0].volume_label.as_deref(), Some("BeOS"));
        // A pure HFS disc is its own primary, never its own hybrid side.
        let mut r = CursorReader(Cursor::new(vec![0u8; 18 * 2048]));
        assert!(detect_hybrid_filesystems(&mut r, FilesystemType::Hfs).is_empty());
    }

    #[test]
    fn detects_iso9660() {
        let img = iso_image_with_label("PROBE_TEST");
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, pvd) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(fs, FilesystemType::Iso9660);
        assert_eq!(pvd.unwrap().volume_id, "PROBE_TEST");
    }

    #[test]
    fn detects_hfs_signature() {
        // Minimal image: empty sector 0..sector 16, HFS MDB signature at byte 1024
        let mut img = vec![0u8; 17 * SECTOR_SIZE as usize];
        img[1024] = 0x42; // 'B'
        img[1025] = 0x44; // 'D'
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, pvd) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(fs, FilesystemType::Hfs);
        assert!(pvd.is_none());
    }

    #[test]
    fn detects_hfsplus_signature() {
        let mut img = vec![0u8; 17 * SECTOR_SIZE as usize];
        img[1024] = 0x48; // 'H'
        img[1025] = 0x2B; // '+'
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, _) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(fs, FilesystemType::HfsPlus);
    }

    #[test]
    fn unknown_for_empty_image() {
        let img = vec![0u8; 17 * SECTOR_SIZE as usize];
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, pvd) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(fs, FilesystemType::Unknown);
        assert!(pvd.is_none());
    }

    /// Write a 512-byte APM PM entry at a 512-byte sub-block of `img`.
    fn write_pm(img: &mut [u8], sub_block: usize, start_block: u32, ptype: &str, map_entries: u32) {
        let o = sub_block * 512;
        img[o] = 0x50; // 'P'
        img[o + 1] = 0x4D; // 'M'
        img[o + 4..o + 8].copy_from_slice(&map_entries.to_be_bytes());
        img[o + 8..o + 12].copy_from_slice(&start_block.to_be_bytes());
        img[o + 12..o + 16].copy_from_slice(&100u32.to_be_bytes());
        img[o + 48..o + 48 + ptype.len()].copy_from_slice(ptype.as_bytes());
    }

    /// Write a minimal HFS MDB (signature + volume name) at `partition_offset`.
    fn write_mdb(img: &mut [u8], partition_offset: usize, name: &str) {
        let o = partition_offset + 1024;
        img[o] = 0x42; // 'B'
        img[o + 1] = 0x44; // 'D'
        img[o + 36] = name.len() as u8;
        img[o + 37..o + 37 + name.len()].copy_from_slice(name.as_bytes());
    }

    /// Build a hybrid image: optional ISO 9660 PVD at sector 16, an APM in
    /// sector 0 (DDM + partition-map entry + one Apple_HFS entry), and an HFS
    /// MDB at the partition offset. `hfs_start_block` is in 512-byte APM units.
    fn hybrid_image(iso_label: Option<&str>, hfs_name: &str, hfs_start_block: u32) -> Vec<u8> {
        let mut img = vec![0u8; 64 * SECTOR_SIZE as usize];
        img[0] = 0x45; // DDM 'E'
        img[1] = 0x52; // 'R'
        write_pm(&mut img, 1, 1, "Apple_partition_map", 2);
        write_pm(&mut img, 2, hfs_start_block, "Apple_HFS", 2);
        write_mdb(&mut img, hfs_start_block as usize * 512, hfs_name);
        if let Some(label) = iso_label {
            let pvd = build_test_pvd_sector(label, 18, 2048);
            let off = PVD_SECTOR as usize * SECTOR_SIZE as usize;
            img[off..off + 2048].copy_from_slice(&pvd);
        }
        img
    }

    #[test]
    fn old_ts_partition_map_detects_hfs() {
        // The Manhole CD: `ER` at block 0, the pre-1986 `TS` map at block 1
        // naming one `TFS1` (HFS) partition at block 6.
        let mut img = vec![0u8; 64 * SECTOR_SIZE as usize];
        img[..2].copy_from_slice(b"ER");
        img[512..514].copy_from_slice(b"TS");
        img[514..518].copy_from_slice(&6u32.to_be_bytes());
        img[518..522].copy_from_slice(&100u32.to_be_bytes());
        img[522..526].copy_from_slice(b"TFS1");
        write_mdb(&mut img, 6 * 512, "Manhole");
        let mut reader = CursorReader(Cursor::new(img));
        let (primary, _) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(primary, FilesystemType::Hfs);
        let (mdb, _, label) = probe_hfs_detail(&mut reader, primary);
        assert!(mdb.is_some());
        assert_eq!(label.as_deref(), Some("Manhole"));
    }

    #[test]
    fn hybrid_hfs_detected_alongside_iso_primary() {
        // The Incredible Machine-style disc: ISO wins the primary probe, the
        // Apple_HFS partition surfaces in hybrid_filesystems. HFS at sub-block 8
        // (byte 4096) keeps the MDB clear of the APM in sector 0.
        let img = hybrid_image(Some("PC_SIDE"), "Mac Side", 8);
        let mut reader = CursorReader(Cursor::new(img));
        let (primary, _) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(primary, FilesystemType::Iso9660);

        let hybrids = detect_hybrid_filesystems(&mut reader, primary);
        assert_eq!(hybrids.len(), 1, "the HFS side must be discoverable");
        assert_eq!(hybrids[0].filesystem, FilesystemType::Hfs);
        assert_eq!(hybrids[0].volume_label.as_deref(), Some("Mac Side"));
        assert_eq!(hybrids[0].partition_offset, 8 * 512);
    }

    #[test]
    fn no_hybrid_without_apm() {
        // A plain ISO with no partition map has no co-resident filesystem.
        let img = iso_image_with_label("PLAIN");
        let mut reader = CursorReader(Cursor::new(img));
        let hybrids = detect_hybrid_filesystems(&mut reader, FilesystemType::Iso9660);
        assert!(hybrids.is_empty());
    }

    #[test]
    fn pure_hfs_partition_not_double_listed() {
        // No ISO: the APM's HFS partition *is* the primary. It must not also
        // appear in hybrid_filesystems.
        let img = hybrid_image(None, "Only Mac", 8);
        let mut reader = CursorReader(Cursor::new(img));
        let (primary, _) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(primary, FilesystemType::Hfs);
        let hybrids = detect_hybrid_filesystems(&mut reader, primary);
        assert!(hybrids.is_empty(), "primary HFS re-listed as a hybrid");
    }

    // ── detect_format tests ────────────────────────────────────────────────

    #[test]
    fn detect_format_by_extension() {
        // These paths don't exist on disk — extension detection requires no I/O.
        assert_eq!(
            detect_format(Path::new("disc.iso")).unwrap(),
            DiscFormat::Iso
        );
        assert_eq!(
            detect_format(Path::new("disc.cue")).unwrap(),
            DiscFormat::BinCue
        );
        assert_eq!(
            detect_format(Path::new("disc.chd")).unwrap(),
            DiscFormat::Chd
        );
    }

    #[test]
    fn detect_format_no_extension_unknown() {
        // File doesn't exist, so Io error is expected.
        let err = detect_format(Path::new("disc_no_ext")).unwrap_err();
        // Either UnsupportedFormat (no ext) or Io (file not found) is acceptable.
        assert!(matches!(
            err,
            OpticaldiscsError::UnsupportedFormat(_) | OpticaldiscsError::Io(_)
        ));
    }

    #[test]
    fn detect_format_magic_bytes_iso() {
        use std::io::Write;

        let mut f = tempfile::Builder::new()
            .suffix(".img") // non-standard extension
            .tempfile()
            .unwrap();

        // Write 17 sectors + 5 bytes of ISO 9660 magic at offset 32769.
        let size = 17 * 2048 + 6;
        let mut buf = vec![0u8; size];
        // "CD001" at offset 32769
        buf[32769..32774].copy_from_slice(b"CD001");
        f.write_all(&buf).unwrap();
        f.flush().unwrap();

        let fmt = detect_format(f.path()).unwrap();
        assert_eq!(fmt, DiscFormat::Iso);
    }

    #[test]
    fn detect_format_magic_bytes_chd() {
        use std::io::Write;

        let mut f = tempfile::Builder::new()
            .suffix(".img") // non-standard extension
            .tempfile()
            .unwrap();

        // CHD magic "MComprHD" at offset 0
        let mut buf = vec![0u8; 256];
        buf[..8].copy_from_slice(b"MComprHD");
        f.write_all(&buf).unwrap();
        f.flush().unwrap();

        let fmt = detect_format(f.path()).unwrap();
        assert_eq!(fmt, DiscFormat::Chd);
    }

    // ── detect_filesystem tests ────────────────────────────────────────────

    #[test]
    fn detect_filesystem_iso9660() {
        let img = iso_image_with_label("FS_TEST");
        let mut reader = CursorReader(Cursor::new(img));
        assert_eq!(
            detect_filesystem(&mut reader).unwrap(),
            FilesystemType::Iso9660
        );
    }

    #[test]
    fn detect_filesystem_unknown() {
        let img = vec![0u8; 17 * SECTOR_SIZE as usize];
        let mut reader = CursorReader(Cursor::new(img));
        assert_eq!(
            detect_filesystem(&mut reader).unwrap(),
            FilesystemType::Unknown
        );
    }

    // ── resolve_apple_hfs tests ───────────────────────────────────────────

    #[test]
    fn resolve_native_hfsplus() {
        // HFS+ signature "H+" at byte 1024
        let mut img = vec![0u8; 4096];
        img[1024] = 0x48; // 'H'
        img[1025] = 0x2B; // '+'
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, 0);
        assert_eq!(fs, FilesystemType::HfsPlus);
        assert_eq!(offset, 0);
    }

    #[test]
    fn resolve_native_hfsx() {
        // HFSX signature "HX" at byte 1024
        let mut img = vec![0u8; 4096];
        img[1024] = 0x48; // 'H'
        img[1025] = 0x58; // 'X'
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, 0);
        assert_eq!(fs, FilesystemType::HfsPlus);
        assert_eq!(offset, 0);
    }

    #[test]
    fn resolve_pure_hfs() {
        // HFS MDB signature "BD" at byte 1024, no embedded HFS+
        let mut img = vec![0u8; 4096];
        img[1024] = 0x42; // 'B'
        img[1025] = 0x44; // 'D'
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, 0);
        assert_eq!(fs, FilesystemType::Hfs);
        assert_eq!(offset, 0);
    }

    #[test]
    fn resolve_embedded_hfsplus() {
        // HFS MDB wrapper with embedded HFS+ volume
        let mut img = vec![0u8; 1024 * 1024]; // 1 MB
                                              // MDB signature at byte 1024
        img[1024] = 0x42; // 'B'
        img[1025] = 0x44; // 'D'
                          // drAlBlkSiz at MDB offset 20 (byte 1044): 4096 bytes
        img[1044..1048].copy_from_slice(&4096u32.to_be_bytes());
        // drAlBlSt at MDB offset 28 (byte 1052): sector 4 (= 2048 bytes)
        img[1052..1054].copy_from_slice(&4u16.to_be_bytes());
        // drEmbedSigWord at MDB offset 124 (byte 1148): "H+"
        img[1148] = 0x48;
        img[1149] = 0x2B;
        // drEmbedExtent.startBlock at MDB offset 126 (byte 1150): block 2
        img[1150..1152].copy_from_slice(&2u16.to_be_bytes());

        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, 0);
        assert_eq!(fs, FilesystemType::HfsPlus);
        // Expected: 0 + 4*512 + 2*4096 = 2048 + 8192 = 10240
        assert_eq!(offset, 10240);
    }

    #[test]
    fn resolve_embedded_hfsplus_with_partition_offset() {
        // Same as above but with a non-zero APM partition offset
        let partition_offset: u64 = 32768; // 64 * 512
        let mut img = vec![0u8; 1024 * 1024];
        let base = partition_offset as usize + 1024;
        img[base] = 0x42; // 'B'
        img[base + 1] = 0x44; // 'D'
        img[base + 20..base + 24].copy_from_slice(&4096u32.to_be_bytes());
        img[base + 28..base + 30].copy_from_slice(&4u16.to_be_bytes());
        img[base + 124] = 0x48;
        img[base + 125] = 0x2B;
        img[base + 126..base + 128].copy_from_slice(&2u16.to_be_bytes());

        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, partition_offset);
        assert_eq!(fs, FilesystemType::HfsPlus);
        // Expected: 32768 + 4*512 + 2*4096 = 32768 + 2048 + 8192 = 43008
        assert_eq!(offset, 43008);
    }

    #[test]
    fn resolve_unknown_signature() {
        let img = vec![0u8; 4096];
        let mut reader = CursorReader(Cursor::new(img));
        let (fs, offset) = resolve_apple_hfs(&mut reader, 0);
        assert_eq!(fs, FilesystemType::Unknown);
        assert_eq!(offset, 0);
    }

    #[test]
    fn probe_sgi_detail_finds_efs_partition() {
        use crate::sgi::tests::build_test_volhdr;
        use crate::sgi::SgiPartitionType;

        // Build a small disc image: SGI volhdr in sector 0, EFS superblock
        // at partition first*512 + 512. Partition uses SYSV type byte 5 to
        // mirror what the IRIX install CDs do.
        const FIRST: u32 = 32;
        let mut parts = vec![(0u32, 0u32, 0u32); 16];
        parts[7] = (1000, FIRST, SgiPartitionType::SysV.as_u32());
        let vh = build_test_volhdr(&parts);

        // Allocate enough sectors to cover partition start + a few sb sectors.
        let total_sectors = (FIRST as u64) + 8;
        let mut img = vec![0u8; (total_sectors * SECTOR_SIZE) as usize];
        img[..vh.len()].copy_from_slice(&vh);

        // Write EFS magic at byte (FIRST*512 + 512 + 28).
        let sb_magic_off = (FIRST as usize) * 512 + 512 + 28;
        img[sb_magic_off..sb_magic_off + 4].copy_from_slice(&0x0007_2959u32.to_be_bytes());

        let mut reader = CursorReader(Cursor::new(img));
        let probe = probe_sgi_detail(&mut reader);
        assert!(probe.header.is_some());
        assert_eq!(probe.filesystem, Some(FilesystemType::Efs));
        assert_eq!(probe.efs_partition_offset, Some((FIRST as u64) * 512));
    }

    #[test]
    fn probe_sgi_detail_returns_none_without_sgi_magic() {
        let img = vec![0u8; 4 * SECTOR_SIZE as usize];
        let mut reader = CursorReader(Cursor::new(img));
        let probe = probe_sgi_detail(&mut reader);
        assert!(probe.header.is_none());
        assert!(probe.efs_partition_offset.is_none());
        assert!(probe.filesystem.is_none());
    }

    #[test]
    fn probe_detects_embedded_hfsplus_without_apm() {
        // Image with HFS MDB at byte 1024 wrapping an embedded HFS+ volume.
        // probe_filesystem should detect this as HfsPlus, not Hfs.
        let mut img = vec![0u8; 17 * SECTOR_SIZE as usize];
        img[1024] = 0x42; // 'B'
        img[1025] = 0x44; // 'D'
                          // drAlBlkSiz = 2048
        img[1044..1048].copy_from_slice(&2048u32.to_be_bytes());
        // drAlBlSt = 0
        img[1052..1054].copy_from_slice(&0u16.to_be_bytes());
        // drEmbedSigWord = 0x482B
        img[1148] = 0x48;
        img[1149] = 0x2B;
        // drEmbedExtent.startBlock = 0
        img[1150..1152].copy_from_slice(&0u16.to_be_bytes());

        let mut reader = CursorReader(Cursor::new(img));
        let (fs, pvd) = probe_filesystem(&mut reader).unwrap();
        assert_eq!(fs, FilesystemType::HfsPlus);
        assert!(pvd.is_none());
    }

    // ── build_bincue_toc tests (feature = "toc") ──────────────────────────
    //
    // Regression coverage for multi-FILE BIN/CUE TOC offsets — see commit log
    // for v0.4.3 "fix multi-FILE BIN/CUE TOC offsets".

    #[cfg(feature = "toc")]
    fn write_bin(dir: &std::path::Path, name: &str, frames: u64, sector_size: u64) -> PathBuf {
        use std::io::Write;
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        let buf = vec![0u8; (frames * sector_size) as usize];
        f.write_all(&buf).unwrap();
        path
    }

    #[cfg(feature = "toc")]
    #[test]
    fn build_bincue_toc_multi_file_offsets_are_absolute() {
        use crate::bincue::{BinTrack, TrackType};

        let tmp = tempfile::tempdir().unwrap();
        // 3 audio tracks, each in its own BIN, each with non-zero local pregap.
        // File lengths (in frames): 20000, 15000, 10000.
        // Local INDEX 01 frames: 0, 224, 148.  (224 = 00:02:74, 148 = 00:01:73)
        let ss = TrackType::Audio.sector_size();
        let p1 = write_bin(tmp.path(), "t1.bin", 20_000, ss);
        let p2 = write_bin(tmp.path(), "t2.bin", 15_000, ss);
        let p3 = write_bin(tmp.path(), "t3.bin", 10_000, ss);

        let tracks = vec![
            BinTrack {
                track_no: 1,
                track_type: TrackType::Audio,
                bin_path: p1,
                file_byte_offset: 0,
                frame_count: 0,
            },
            BinTrack {
                track_no: 2,
                track_type: TrackType::Audio,
                bin_path: p2,
                file_byte_offset: 224 * ss,
                frame_count: 0,
            },
            BinTrack {
                track_no: 3,
                track_type: TrackType::Audio,
                bin_path: p3,
                file_byte_offset: 148 * ss,
                frame_count: 0,
            },
        ];

        let toc = build_bincue_toc(&tracks).expect("toc");

        // DiscTOC::from_tracks adds a 150-frame pregap to every offset and
        // to the lead-out.  Raw offsets we fed: 0, 20000+224, 35000+148.
        let offsets: Vec<u32> = toc.track_offsets.to_vec();
        assert_eq!(offsets, vec![150, 20_224 + 150, 35_148 + 150]);

        // Strictly increasing offsets (MusicBrainz requirement).
        assert!(
            offsets.windows(2).all(|w| w[0] < w[1]),
            "offsets must increase: {offsets:?}"
        );

        // Lead-out = sum of all file frames + 150 pregap.
        assert_eq!(toc.lead_out, 20_000 + 15_000 + 10_000 + 150);

        // to_toc_string is also monotonic across track offsets.
        // Format: "first_track+track_count+leadout+offset1+offset2+…"
        let s = toc.to_toc_string();
        let nums: Vec<u32> = s.split('+').skip(3).map(|n| n.parse().unwrap()).collect();
        assert_eq!(nums, offsets);
    }

    #[cfg(feature = "toc")]
    #[test]
    fn build_bincue_toc_single_bin_unchanged() {
        use crate::bincue::{BinTrack, TrackType};

        // Single shared BIN: every track's file_byte_offset is already an
        // absolute disc position, so behavior must match the pre-fix code.
        let tmp = tempfile::tempdir().unwrap();
        let ss = TrackType::Audio.sector_size();
        let total_frames = 50_000u64;
        let bin = write_bin(tmp.path(), "all.bin", total_frames, ss);

        let tracks = vec![
            BinTrack {
                track_no: 1,
                track_type: TrackType::Audio,
                bin_path: bin.clone(),
                file_byte_offset: 0,
                frame_count: 20_000,
            },
            BinTrack {
                track_no: 2,
                track_type: TrackType::Audio,
                bin_path: bin.clone(),
                file_byte_offset: 20_000 * ss,
                frame_count: 15_000,
            },
            BinTrack {
                track_no: 3,
                track_type: TrackType::Audio,
                bin_path: bin,
                file_byte_offset: 35_000 * ss,
                frame_count: 15_000,
            },
        ];

        let toc = build_bincue_toc(&tracks).expect("toc");
        let offsets: Vec<u32> = toc.track_offsets.to_vec();
        assert_eq!(offsets, vec![150, 20_000 + 150, 35_000 + 150]);
        assert_eq!(toc.lead_out, total_frames as u32 + 150);
    }
}

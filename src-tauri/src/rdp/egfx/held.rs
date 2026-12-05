//! The held regions of a graphics connection (spec rdp-h264-zero-copy,
//! task 3.6; requirements 1.2, 1.3, 1.4).
//!
//! The held region of a surface is the set of its pixels whose newest content
//! is an H.264 picture on the GPU and not in upstream's CPU surface. The tap
//! asks [`HeldRegions::effect`] what each command does before forwarding it,
//! pays back what [`HeldRegions::pay_back_first`] names (reads the held pixels
//! from the GPU and writes them into upstream's surface, then
//! [`HeldRegions::paid_back`]), forwards the command and then calls
//! [`HeldRegions::apply`]. An H.264 update sent to the GPU joins the region
//! through [`HeldRegions::hold`].
//!
//! The classification follows what `ironrdp-egfx` 0.5.0 does with each
//! command (`client.rs`, `handle_pdu`, and `compositor.rs`), not the command
//! names. Where the written pixels cannot be known exactly here, the answer
//! is [`Effect::WritesWithin`]: pay back first and subtract nothing, which is
//! right whatever upstream then writes. Subtracting pixels upstream does not
//! write would show stale CPU pixels; keeping pixels upstream does write would
//! hide them behind an older GPU picture.
//!
//! Known limitation on failing input: a write upstream fails to perform still
//! shrinks the held region here, so the older CPU pixels show where upstream
//! alone would show the H.264 picture. Cases: a Planar or ClearCodec update
//! whose decode fails and which upstream drops; an Uncompressed update with
//! short data; upstream's compositor refusing memory for a surface or a cache
//! slot, or dropping a cache above its cap on a graphics reset. The tap
//! (task 3.7) compares upstream's public
//! `GraphicsPipelineClient::dropped_updates()` before and after forwarding a
//! command classified as a write and, if it grew, pays that surface back
//! after forwarding instead of trusting the subtraction. Memory refusals
//! cannot be detected through upstream's public API.
//!
//! A command naming a surface or cache slot unknown here touches no held
//! pixel: upstream rejects it (`WireToSurface1`, `WireToSurface2`) or ignores
//! it (every other command), and no region exists for such a surface.

use std::collections::HashMap;

use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, Point};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::renderer::picture::{OutputPoint, SurfaceRect};
use crate::renderer::region::Region;

/// The most read-backs a connection makes and stays on the GPU; one more
/// makes every surface ineligible ([`Ineligible::TooManyReadBacks`]).
///
/// Provisional: 32 per connection until the measurement of task 3.9 sets it.
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub const MAX_READ_BACKS: u32 = 32;

/// A graphics surface as the host numbers it (`surfaceId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub struct SurfaceId(pub u16);

/// A bitmap cache slot as the host numbers it (`cacheSlot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
struct CacheSlot(u16);

/// The part of a surface a command reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum Area {
    /// The rectangle, already clipped to the surface and not empty.
    Rect(SurfaceRect),
    Whole,
}

/// Pixels of one surface a command reads (or may change in an unknown way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub struct Read {
    pub surface: SurfaceId,
    pub area: Area,
}

/// Pixels of one surface a command overwrites completely.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub struct Write {
    pub surface: SurfaceId,
    /// Clipped to the surface, not empty, in command order; never an empty
    /// list.
    pub rects: Vec<SurfaceRect>,
}

/// Which surfaces a command empties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum Emptied {
    /// Deleted, or created anew.
    Surface(SurfaceId),
    /// `ResetGraphics` destroys every surface.
    All,
}

/// What a graphics command does to held pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum Effect {
    /// Touches no held pixel.
    Nothing,
    /// Reads pixels: a cache store, or a new mapping (upstream repaints the
    /// whole surface from its CPU pixels at the new place).
    Reads(Read),
    /// Overwrites the rectangles: they leave the held region.
    Writes(Write),
    /// `SurfaceToSurface`: reads the source, then overwrites the destination.
    Copies { read: Read, write: Write },
    /// Changes pixels within the area that cannot be told exactly here, or
    /// keeps part of their old content (an alpha update). Handled as a
    /// reader: the held pixels it touches are paid back first and nothing is
    /// subtracted.
    WritesWithin(Read),
    /// Empties surfaces.
    Empties(Emptied),
    /// A command this build does not know (`GfxPdu` is `non_exhaustive`):
    /// every held pixel is paid back first.
    Unrecognized,
}

/// Whether the session has a GPU picture to draw H.264 pictures into; the
/// caller knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum GpuPicture {
    Present,
    Absent,
}

/// Whether an H.264 update of a surface may go to the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum Eligibility {
    /// The surface's pixel (x, y) is the output's pixel `origin` + (x, y).
    Eligible {
        origin: OutputPoint,
    },
    Ineligible(Ineligible),
}

/// Why an H.264 update takes the CPU mode, first reason that applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub enum Ineligible {
    /// The connection left the GPU for good ([`HeldRegions::leave_gpu`]).
    LeftGpu,
    NoGpuPicture,
    /// More than [`MAX_READ_BACKS`] read-backs on this connection.
    TooManyReadBacks,
    UnknownSurface,
    NotMapped,
    MappedScaled,
    MappedToWindow,
}

/// Where a surface is shown, as the last mapping command said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
enum Mapping {
    Unmapped,
    Output(OutputPoint),
    ScaledOutput,
    /// `MapSurfaceToWindow` or `MapSurfaceToScaledWindow`. Upstream ignores
    /// a window mapping it cannot present and keeps the previous one; taking
    /// the window here anyway only sends more updates to the CPU mode.
    Window,
}

/// Whether the connection may still send pictures to the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
enum GpuUse {
    #[default]
    Allowed,
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
struct Size {
    width: u16,
    height: u16,
}

#[derive(Debug)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
struct SurfaceState {
    size: Size,
    mapping: Mapping,
    held: Region,
}

/// The held regions, surface mappings and cache slot sizes of one graphics
/// connection, and its read-back count. Used on the session's thread only.
#[derive(Debug, Default)]
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
pub struct HeldRegions {
    surfaces: HashMap<SurfaceId, SurfaceState>,
    /// The size of each slot as the last `SurfaceToCache` stored it; a slot
    /// missing here has an unknown size (never stored, evicted, imported).
    cache: HashMap<CacheSlot, Size>,
    read_backs: u32,
    gpu: GpuUse,
}

#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
impl HeldRegions {
    /// What `pdu` does to held pixels, given the surfaces and cache slots
    /// known before it.
    pub fn effect(&self, pdu: &GfxPdu) -> Effect {
        match pdu {
            GfxPdu::WireToSurface1(update) => {
                let Some(size) = self.size(update.surface_id) else {
                    return Effect::Nothing;
                };
                let surface = SurfaceId(update.surface_id);
                let wire = &update.destination_rectangle;
                // Upstream refuses an inverted destination with an error.
                if wire.left > wire.right || wire.top > wire.bottom {
                    return Effect::Nothing;
                }
                let destination = clip(wire, size);
                match update.codec_id {
                    // Each paints the whole destination (`decode_planar`,
                    // `decode_clearcodec`, `handle_uncompressed`).
                    Codec1Type::Uncompressed | Codec1Type::Planar | Codec1Type::ClearCodec => {
                        destination.map_or(Effect::Nothing, |destination| {
                            Effect::Writes(Write {
                                surface,
                                rects: vec![destination],
                            })
                        })
                    }
                    // RemoteFX paints only the tiles of its region inside
                    // the destination; Alpha replaces the alpha channel of
                    // the destination and keeps its colour.
                    Codec1Type::RemoteFx | Codec1Type::Alpha => {
                        destination.map_or(Effect::Nothing, |destination| {
                            Effect::WritesWithin(Read {
                                surface,
                                area: Area::Rect(destination),
                            })
                        })
                    }
                    // H.264 forwarded to upstream paints each region
                    // rectangle of its data clipped only to the surface and
                    // the picture, not to the destination (`decode_avc420`;
                    // `decode_avc444` never sees the destination).
                    Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2 => {
                        self.within_whole(update.surface_id)
                    }
                }
            }
            // Progressive tiles land anywhere on the surface.
            GfxPdu::WireToSurface2(update) => self.within_whole(update.surface_id),
            GfxPdu::SolidFill(fill) => {
                let Some(size) = self.size(fill.surface_id) else {
                    return Effect::Nothing;
                };
                let rects = fill
                    .rectangles
                    .iter()
                    .filter_map(|rect| clip(rect, size))
                    .collect();
                writes(SurfaceId(fill.surface_id), rects).map_or(Effect::Nothing, Effect::Writes)
            }
            GfxPdu::SurfaceToSurface(copy) => {
                let (Some(source), Some(target)) = (
                    self.size(copy.source_surface_id),
                    self.size(copy.destination_surface_id),
                ) else {
                    return Effect::Nothing;
                };
                let Some(read) = source_rect(&copy.source_rectangle, source) else {
                    return Effect::Nothing;
                };
                let rects = placed(
                    &copy.destination_points,
                    read.width(),
                    read.height(),
                    target,
                );
                match writes(SurfaceId(copy.destination_surface_id), rects) {
                    Some(write) => Effect::Copies {
                        read: Read {
                            surface: SurfaceId(copy.source_surface_id),
                            area: Area::Rect(read),
                        },
                        write,
                    },
                    None => Effect::Nothing,
                }
            }
            GfxPdu::SurfaceToCache(store) => self
                .size(store.surface_id)
                .and_then(|size| source_rect(&store.source_rectangle, size))
                .map_or(Effect::Nothing, |read| {
                    Effect::Reads(Read {
                        surface: SurfaceId(store.surface_id),
                        area: Area::Rect(read),
                    })
                }),
            GfxPdu::CacheToSurface(paste) => {
                let Some(target) = self.size(paste.surface_id) else {
                    return Effect::Nothing;
                };
                let Some(tile) = self.cache.get(&CacheSlot(paste.cache_slot)) else {
                    return self.within_whole(paste.surface_id);
                };
                let rects = placed(&paste.destination_points, tile.width, tile.height, target);
                writes(SurfaceId(paste.surface_id), rects).map_or(Effect::Nothing, Effect::Writes)
            }
            GfxPdu::CreateSurface(create) if create.width == 0 || create.height == 0 => {
                Effect::Nothing
            }
            GfxPdu::CreateSurface(create) => {
                Effect::Empties(Emptied::Surface(SurfaceId(create.surface_id)))
            }
            GfxPdu::DeleteSurface(delete) => match self.size(delete.surface_id) {
                Some(_) => Effect::Empties(Emptied::Surface(SurfaceId(delete.surface_id))),
                None => Effect::Nothing,
            },
            GfxPdu::ResetGraphics(_) => Effect::Empties(Emptied::All),
            GfxPdu::MapSurfaceToOutput(map) => self.reads_whole(map.surface_id),
            GfxPdu::MapSurfaceToScaledOutput(map) => self.reads_whole(map.surface_id),
            GfxPdu::MapSurfaceToWindow(map) => self.reads_whole(map.surface_id),
            GfxPdu::MapSurfaceToScaledWindow(map) => self.reads_whole(map.surface_id),
            GfxPdu::DeleteEncodingContext(_)
            | GfxPdu::EvictCacheEntry(_)
            | GfxPdu::StartFrame(_)
            | GfxPdu::EndFrame(_)
            | GfxPdu::FrameAcknowledge(_)
            | GfxPdu::CacheImportOffer(_)
            | GfxPdu::CacheImportReply(_)
            | GfxPdu::CapabilitiesAdvertise(_)
            | GfxPdu::CapabilitiesConfirm(_)
            | GfxPdu::QoeFrameAcknowledge(_) => Effect::Nothing,
            // `GfxPdu` is `non_exhaustive`, so this arm cannot go; every
            // variant of 0.5.0 is listed above. Re-check on a version change.
            _ => Effect::Unrecognized,
        }
    }

    /// The surfaces whose held pixels must be paid back before a command with
    /// `effect` is forwarded, in id order. The whole held region of each is
    /// paid back, not only the touched part.
    pub fn pay_back_first(&self, effect: &Effect) -> Vec<SurfaceId> {
        let read = match effect {
            Effect::Reads(read) | Effect::WritesWithin(read) | Effect::Copies { read, .. } => read,
            Effect::Unrecognized => {
                let mut all: Vec<SurfaceId> = self.held().map(|(surface, _)| surface).collect();
                all.sort_unstable();
                return all;
            }
            Effect::Nothing | Effect::Writes(_) | Effect::Empties(_) => return Vec::new(),
        };
        let touched = self
            .region(read.surface)
            .is_some_and(|held| match read.area {
                Area::Rect(rect) => held.intersects(rect),
                Area::Whole => !held.is_empty(),
            });
        if touched {
            vec![read.surface]
        } else {
            Vec::new()
        }
    }

    /// Records that the held pixels of `surface` are now in upstream's
    /// surface: its region empties and, if it held anything, the read-back
    /// count grows by one.
    pub fn paid_back(&mut self, surface: SurfaceId) {
        if let Some(state) = self.surfaces.get_mut(&surface)
            && !state.held.is_empty()
        {
            state.held = Region::default();
            self.read_backs = self.read_backs.saturating_add(1);
        }
    }

    /// Updates the state after `pdu` was forwarded (after any pay-back it
    /// needed): written rectangles leave the held region, and surfaces,
    /// mappings and cache slot sizes follow upstream's.
    pub fn apply(&mut self, pdu: &GfxPdu) {
        match self.effect(pdu) {
            Effect::Writes(write) | Effect::Copies { write, .. } => {
                if let Some(state) = self.surfaces.get_mut(&write.surface) {
                    for rect in write.rects {
                        state.held.subtract(rect);
                    }
                }
            }
            // Upstream stores exactly the pixels read, so the slot takes
            // their size.
            Effect::Reads(Read {
                area: Area::Rect(read),
                ..
            }) => {
                if let GfxPdu::SurfaceToCache(store) = pdu {
                    self.cache.insert(
                        CacheSlot(store.cache_slot),
                        Size {
                            width: read.width(),
                            height: read.height(),
                        },
                    );
                }
            }
            Effect::Empties(_)
            | Effect::Reads(_)
            | Effect::WritesWithin(_)
            | Effect::Nothing
            | Effect::Unrecognized => {}
        }
        self.track(pdu);
    }

    /// Adds the rectangles of an H.264 update sent to the GPU, clipped to the
    /// surface. An unknown surface holds nothing.
    pub fn hold(&mut self, surface: SurfaceId, rects: &[SurfaceRect]) {
        let Some(state) = self.surfaces.get_mut(&surface) else {
            return;
        };
        for rect in rects {
            let clipped = SurfaceRect::new(
                rect.left(),
                rect.top(),
                rect.right().min(state.size.width),
                rect.bottom().min(state.size.height),
            );
            if let Some(clipped) = clipped {
                state.held.add(clipped);
            }
        }
    }

    /// The held region of `surface` in surface coordinates; `None` for an
    /// unknown surface.
    pub fn region(&self, surface: SurfaceId) -> Option<&Region> {
        self.surfaces.get(&surface).map(|state| &state.held)
    }

    /// Every surface that holds pixels, in no particular order.
    pub fn held(&self) -> impl Iterator<Item = (SurfaceId, &Region)> {
        self.surfaces
            .iter()
            .filter(|(_, state)| !state.held.is_empty())
            .map(|(&surface, state)| (surface, &state.held))
    }

    /// Whether an H.264 update of `surface` may go to the GPU now.
    pub fn eligibility(&self, surface: SurfaceId, picture: GpuPicture) -> Eligibility {
        let refused = Eligibility::Ineligible;
        if self.gpu == GpuUse::Left {
            return refused(Ineligible::LeftGpu);
        }
        if picture == GpuPicture::Absent {
            return refused(Ineligible::NoGpuPicture);
        }
        if self.read_backs > MAX_READ_BACKS {
            return refused(Ineligible::TooManyReadBacks);
        }
        let Some(state) = self.surfaces.get(&surface) else {
            return refused(Ineligible::UnknownSurface);
        };
        match state.mapping {
            Mapping::Output(origin) => Eligibility::Eligible { origin },
            Mapping::Unmapped => refused(Ineligible::NotMapped),
            Mapping::ScaledOutput => refused(Ineligible::MappedScaled),
            Mapping::Window => refused(Ineligible::MappedToWindow),
        }
    }

    /// From now on no surface is eligible. The caller pays back what
    /// [`Self::held`] lists.
    pub fn leave_gpu(&mut self) {
        self.gpu = GpuUse::Left;
    }

    /// The read-backs of this connection so far.
    pub fn read_backs(&self) -> u32 {
        self.read_backs
    }

    /// Follows upstream's `request_protocol_reset`, which drops every surface
    /// and the bitmap cache without a command from the host.
    pub fn reset_protocol(&mut self) {
        self.surfaces.clear();
        self.cache.clear();
    }

    /// Surfaces, mappings and the slots upstream forgets, as `handle_pdu`
    /// tracks them.
    fn track(&mut self, pdu: &GfxPdu) {
        match pdu {
            GfxPdu::CreateSurface(create) if create.width != 0 && create.height != 0 => {
                self.surfaces.insert(
                    SurfaceId(create.surface_id),
                    SurfaceState {
                        size: Size {
                            width: create.width,
                            height: create.height,
                        },
                        mapping: Mapping::Unmapped,
                        held: Region::default(),
                    },
                );
            }
            GfxPdu::DeleteSurface(delete) => {
                self.surfaces.remove(&SurfaceId(delete.surface_id));
            }
            // Every surface goes; the bitmap cache stays (`Compositor::reset`).
            GfxPdu::ResetGraphics(_) => self.surfaces.clear(),
            GfxPdu::MapSurfaceToOutput(map) => self.map(
                map.surface_id,
                Mapping::Output(OutputPoint {
                    x: map.output_origin_x,
                    y: map.output_origin_y,
                }),
            ),
            GfxPdu::MapSurfaceToScaledOutput(map) => {
                self.map(map.surface_id, Mapping::ScaledOutput)
            }
            GfxPdu::MapSurfaceToWindow(map) => self.map(map.surface_id, Mapping::Window),
            GfxPdu::MapSurfaceToScaledWindow(map) => self.map(map.surface_id, Mapping::Window),
            GfxPdu::EvictCacheEntry(evict) => {
                self.cache.remove(&CacheSlot(evict.cache_slot));
            }
            // Upstream fills these slots from the persistent cache with
            // tiles of sizes not known here.
            GfxPdu::CacheImportReply(reply) => {
                for &slot in &reply.cache_slots {
                    self.cache.remove(&CacheSlot(slot));
                }
            }
            _ => {}
        }
    }

    fn map(&mut self, surface_id: u16, mapping: Mapping) {
        if let Some(state) = self.surfaces.get_mut(&SurfaceId(surface_id)) {
            state.mapping = mapping;
        }
    }

    fn size(&self, surface_id: u16) -> Option<Size> {
        self.surfaces
            .get(&SurfaceId(surface_id))
            .map(|state| state.size)
    }

    fn reads_whole(&self, surface_id: u16) -> Effect {
        self.size(surface_id).map_or(Effect::Nothing, |_| {
            Effect::Reads(Read {
                surface: SurfaceId(surface_id),
                area: Area::Whole,
            })
        })
    }

    fn within_whole(&self, surface_id: u16) -> Effect {
        self.size(surface_id).map_or(Effect::Nothing, |_| {
            Effect::WritesWithin(Read {
                surface: SurfaceId(surface_id),
                area: Area::Whole,
            })
        })
    }
}

/// `rects` as a write of `surface`, or `None` when no rectangle remains.
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
fn writes(surface: SurfaceId, rects: Vec<SurfaceRect>) -> Option<Write> {
    (!rects.is_empty()).then_some(Write { surface, rects })
}

/// The pixels of the wire rectangle `rect` inside a surface of `size`;
/// `None` when inverted or nothing remains.
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
fn clip(rect: &ExclusiveRectangle, size: Size) -> Option<SurfaceRect> {
    SurfaceRect::new(
        rect.left,
        rect.top,
        rect.right.min(size.width),
        rect.bottom.min(size.height),
    )
    .filter(|clipped| !clipped.is_empty())
}

/// The source pixels upstream copies from `rect` of a surface of `size`
/// (`compositor.rs`: width and height clamped to the surface, an inverted
/// rectangle copies nothing); `None` when it copies nothing.
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
fn source_rect(rect: &ExclusiveRectangle, size: Size) -> Option<SurfaceRect> {
    let width = rect
        .right
        .saturating_sub(rect.left)
        .min(size.width.saturating_sub(rect.left));
    let height = rect
        .bottom
        .saturating_sub(rect.top)
        .min(size.height.saturating_sub(rect.top));
    SurfaceRect::new(
        rect.left,
        rect.top,
        rect.left.checked_add(width)?,
        rect.top.checked_add(height)?,
    )
    .filter(|read| !read.is_empty())
}

/// A `width` by `height` tile placed at each of `points` on a surface of
/// `size`, clipped to it; points whose tile falls outside are dropped.
#[cfg_attr(not(test), expect(dead_code, reason = "the tap uses it (task 3.7)"))]
fn placed(points: &[Point], width: u16, height: u16, size: Size) -> Vec<SurfaceRect> {
    let edge = |start: u16, extent: u16, limit: u16| {
        u16::try_from((u32::from(start) + u32::from(extent)).min(u32::from(limit))).ok()
    };
    points
        .iter()
        .filter_map(|point| {
            let right = edge(point.x, width, size.width)?;
            let bottom = edge(point.y, height, size.height)?;
            SurfaceRect::new(point.x, point.y, right, bottom).filter(|rect| !rect.is_empty())
        })
        .collect()
}

#[cfg(test)]
mod tests;

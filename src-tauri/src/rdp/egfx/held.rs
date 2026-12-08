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

use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, MapSurfaceToScaledOutputPdu, Point};
use ironrdp_pdu::geometry::ExclusiveRectangle;

pub use crate::renderer::picture::SurfaceId;
use crate::renderer::picture::{OutputPoint, OutputRect, SurfaceRect};
use crate::renderer::region::{Region, merge_touching};

/// The most read-backs a connection makes and stays on the GPU; one more
/// makes every surface ineligible ([`Ineligible::TooManyReadBacks`]).
///
/// Provisional: 32 per connection until the measurement of task 3.9 sets it.
pub const MAX_READ_BACKS: u32 = 32;

/// A bitmap cache slot as the host numbers it (`cacheSlot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheSlot(u16);

/// The part of a surface a command reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    /// The rectangle, already clipped to the surface and not empty.
    Rect(SurfaceRect),
    Whole,
}

/// Pixels of one surface a command reads (or may change in an unknown way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub surface: SurfaceId,
    pub area: Area,
}

/// Pixels of one surface a command overwrites completely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Write {
    pub surface: SurfaceId,
    /// Clipped to the surface, not empty, in command order; never an empty
    /// list.
    pub rects: Vec<SurfaceRect>,
}

/// Which surfaces a command empties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emptied {
    /// Deleted, or created anew.
    Surface(SurfaceId),
    /// `ResetGraphics` destroys every surface.
    All,
}

/// What a graphics command does to held pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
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
pub enum GpuPicture {
    Present,
    Absent,
}

/// Whether an H.264 update of a surface may go to the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    /// The surface's pixel (x, y) is the output's pixel `origin` + (x, y).
    Eligible {
        origin: OutputPoint,
    },
    Ineligible(Ineligible),
}

/// Why an H.264 update takes the CPU mode, first reason that applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
enum Mapping {
    Unmapped,
    Output(OutputPoint),
    /// Scaled into this rectangle of the output.
    ScaledOutput(OutputRect),
    /// `MapSurfaceToWindow` or `MapSurfaceToScaledWindow` that upstream took.
    /// Upstream ignores a window mapping it cannot present and keeps the
    /// previous one ([`window_taken`]); so does this.
    Window,
}

/// Whether the connection may still send pictures to the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GpuUse {
    #[default]
    Allowed,
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Size {
    width: u16,
    height: u16,
}

#[derive(Debug)]
struct SurfaceState {
    size: Size,
    mapping: Mapping,
    held: Region,
}

/// The held regions, surface mappings and cache slot sizes of one graphics
/// connection, and its read-back count. Used on the session's thread only.
#[derive(Debug, Default)]
pub struct HeldRegions {
    surfaces: HashMap<SurfaceId, SurfaceState>,
    /// The size of each slot as the last `SurfaceToCache` stored it; a slot
    /// missing here has an unknown size (never stored, evicted, imported).
    cache: HashMap<CacheSlot, Size>,
    read_backs: u32,
    gpu: GpuUse,
}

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

    /// Counts a read-back that paid back no held region: an AVC444 surface's
    /// 4:4:4 picture brought back from the GPU (spec rdp-h264-zero-copy,
    /// task 4.2), which blocks the session's thread as long.
    pub fn count_read_back(&mut self) {
        self.read_backs = self.read_backs.saturating_add(1);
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
    /// surface, as they are, for tests; the tap holds them merged
    /// ([`Self::hold_merged`]). An unknown surface holds nothing.
    #[cfg(test)]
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

    /// Holds the rectangles of an H.264 update sent to the GPU, merged:
    /// what [`Self::with_held`] gives. An unknown surface holds nothing.
    pub fn hold_merged(&mut self, surface: SurfaceId, rects: &[SurfaceRect]) {
        if let Some(held) = self.with_held(surface, rects)
            && let Some(state) = self.surfaces.get_mut(&surface)
        {
            state.held = held;
        }
    }

    /// `surface`'s held region with `rects` of a picture held too, clipped
    /// to the surface, and merged (task 4.2 fix round): the rectangles are
    /// merged where they share a whole edge before they are added, and the
    /// region after. The same pixels in fewer rectangles, so a picture
    /// whose many region rectangles tile an area (a host's full-screen
    /// update) stays within the caps, and costs about its merged count
    /// times the region rather than its own. `None` for an unknown surface.
    pub fn with_held(&self, surface: SurfaceId, rects: &[SurfaceRect]) -> Option<Region> {
        let state = self.surfaces.get(&surface)?;
        let mut clipped: Vec<SurfaceRect> = rects
            .iter()
            .filter_map(|rect| {
                SurfaceRect::new(
                    rect.left(),
                    rect.top(),
                    rect.right().min(state.size.width),
                    rect.bottom().min(state.size.height),
                )
            })
            .filter(|rect| !rect.is_empty())
            .collect();
        merge_touching(&mut clipped);
        let mut held = state.held.clone();
        for rect in clipped {
            held.add(rect);
        }
        held.merge();
        Some(held)
    }

    /// Where `surface` is and how it is shown, for the log: its size and
    /// mapping (task 4.2 fix round).
    pub fn describe(&self, surface: SurfaceId) -> String {
        let Some(state) = self.surfaces.get(&surface) else {
            return "unknown".to_owned();
        };
        let Size { width, height } = state.size;
        let mapping = match state.mapping {
            Mapping::Unmapped => "not mapped".to_owned(),
            Mapping::Output(origin) => {
                format!("mapped to the output at ({}, {})", origin.x, origin.y)
            }
            Mapping::ScaledOutput(area) => format!(
                "mapped scaled to {}x{} at ({}, {})",
                area.width(),
                area.height(),
                area.left(),
                area.top()
            ),
            Mapping::Window => "mapped to a window".to_owned(),
        };
        format!("{width}x{height}, {mapping}")
    }

    /// The other surfaces shown on the output and their areas there, in id
    /// order.
    pub fn others_on_output(&self, surface: SurfaceId) -> Vec<(SurfaceId, OutputRect)> {
        let mut others: Vec<(SurfaceId, OutputRect)> = self
            .surfaces
            .keys()
            .filter(|&&other| other != surface)
            .filter_map(|&other| Some((other, self.output_area(other)?)))
            .collect();
        others.sort_unstable_by_key(|(other, _)| *other);
        others
    }

    /// Whether another surface on the output is shown on any of `rects` of
    /// `surface` at `origin`. Upstream's compositor writes each surface's
    /// dirty rectangles into the output in the order they were drawn, so
    /// where two surfaces' areas meet the output's pixels follow an order a
    /// held region in output coordinates cannot; elsewhere they come from
    /// the one surface shown there. So only an update that paints where
    /// another surface is shown takes the CPU mode (task 4.2 fix round;
    /// before, any update of a surface whose area met another's). Held
    /// pixels never lie in another surface's area: a mapping that shows a
    /// surface over them pays them back first ([`Self::covered_by_mapping`]).
    pub fn shown_over(
        &self,
        surface: SurfaceId,
        origin: OutputPoint,
        rects: &[SurfaceRect],
    ) -> bool {
        let others = self.others_on_output(surface);
        !others.is_empty()
            && rects
                .iter()
                .filter_map(|&rect| placed_rect(origin, rect))
                .any(|placed| others.iter().any(|&(_, area)| meets(placed, area)))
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
            Mapping::ScaledOutput(_) => refused(Ineligible::MappedScaled),
            Mapping::Window => refused(Ineligible::MappedToWindow),
        }
    }

    /// The origin of `surface` when it is mapped unscaled to the output: its
    /// pixel (x, y) is the output's pixel `origin` + (x, y).
    pub fn origin(&self, surface: SurfaceId) -> Option<OutputPoint> {
        match self.surfaces.get(&surface)?.mapping {
            Mapping::Output(origin) => Some(origin),
            Mapping::Unmapped | Mapping::ScaledOutput(_) | Mapping::Window => None,
        }
    }

    /// The output pixels `surface` is shown on: its own rectangle at its
    /// origin, or the rectangle it is scaled into; `None` for a surface not
    /// on the output (unknown, unmapped, or in a window).
    pub fn output_area(&self, surface: SurfaceId) -> Option<OutputRect> {
        let state = self.surfaces.get(&surface)?;
        match state.mapping {
            Mapping::Output(origin) => placed_area(origin, state.size),
            Mapping::ScaledOutput(area) => Some(area),
            Mapping::Unmapped | Mapping::Window => None,
        }
    }

    /// Whether another surface on the output is shown on pixels of
    /// `surface`'s area, for tests: until the task 4.2 fix round such a
    /// surface's updates all took the CPU mode; now only those that paint
    /// where another surface is shown do ([`Self::shown_over`]).
    #[cfg(test)]
    pub fn shares_output(&self, surface: SurfaceId) -> bool {
        let Some(area) = self.output_area(surface) else {
            return false;
        };
        self.surfaces
            .keys()
            .filter(|&&other| other != surface)
            .filter_map(|&other| self.output_area(other))
            .any(|other| meets(area, other))
    }

    /// The surfaces other than the one `pdu` maps whose held pixels lie in
    /// the output area the mapping gives that surface, in id order. Upstream
    /// shows the mapped surface there from the frame's end on, over those
    /// pixels, so they are paid back first, as for a reader: then the
    /// output holds what upstream alone would show (task 3.7).
    pub fn covered_by_mapping(&self, pdu: &GfxPdu) -> Vec<SurfaceId> {
        let Some((mapped, area)) = self.mapped_area(pdu) else {
            return Vec::new();
        };
        let mut covered: Vec<SurfaceId> = self
            .placed()
            .filter(|(surface, _, _)| *surface != mapped)
            .filter(|(_, origin, held)| {
                held.rects()
                    .iter()
                    .filter_map(|&rect| placed_rect(*origin, rect))
                    .any(|rect| meets(rect, area))
            })
            .map(|(surface, _, _)| surface)
            .collect();
        covered.sort_unstable();
        covered
    }

    /// The surface a mapping command `pdu` maps to the output and the output
    /// area it gives it, for a surface known here; `None` for any other
    /// command. Upstream repaints the whole surface there at the frame's
    /// end.
    pub fn mapped_area(&self, pdu: &GfxPdu) -> Option<(SurfaceId, OutputRect)> {
        match pdu {
            GfxPdu::MapSurfaceToOutput(map) => {
                let size = self.size(map.surface_id)?;
                let origin = OutputPoint {
                    x: map.output_origin_x,
                    y: map.output_origin_y,
                };
                Some((SurfaceId(map.surface_id), placed_area(origin, size)?))
            }
            GfxPdu::MapSurfaceToScaledOutput(map) => {
                self.size(map.surface_id)?;
                Some((SurfaceId(map.surface_id), scaled_area(map)?))
            }
            _ => None,
        }
    }

    /// The known surface a mapping command `pdu` moves, if upstream takes the
    /// mapping: to the output (always), or to a window it can present
    /// ([`window_taken`]). Upstream keeps showing the surface where it was
    /// for a window mapping it refuses. `None` for any other command.
    pub fn moved(&self, pdu: &GfxPdu) -> Option<SurfaceId> {
        let (surface_id, taken) = match pdu {
            GfxPdu::MapSurfaceToOutput(map) => (map.surface_id, true),
            GfxPdu::MapSurfaceToScaledOutput(map) => (map.surface_id, true),
            GfxPdu::MapSurfaceToWindow(map) => {
                let size = self.size(map.surface_id)?;
                let mapped = (map.mapped_width, map.mapped_height);
                (map.surface_id, window_taken(size, mapped, mapped))
            }
            GfxPdu::MapSurfaceToScaledWindow(map) => {
                let size = self.size(map.surface_id)?;
                let mapped = (map.mapped_width, map.mapped_height);
                let target = (map.target_width, map.target_height);
                (map.surface_id, window_taken(size, mapped, target))
            }
            _ => return None,
        };
        self.size(surface_id)?;
        taken.then_some(SurfaceId(surface_id))
    }

    /// The rectangles of `surface`'s held region; 0 for an unknown surface.
    pub fn held_rects(&self, surface: SurfaceId) -> usize {
        self.region(surface).map_or(0, |held| held.rects().len())
    }

    /// The rectangles of every surface's held region together.
    pub fn total_held_rects(&self) -> usize {
        self.held().map(|(_, held)| held.rects().len()).sum()
    }

    /// The surfaces that hold pixels and are shown unscaled on the output,
    /// with their origin and held region, in no particular order: the held
    /// pixels of the output (held pixels exist only on such surfaces, since
    /// only their updates go to the GPU and every mapping change pays back
    /// first).
    pub fn placed(&self) -> impl Iterator<Item = (SurfaceId, OutputPoint, &Region)> {
        self.surfaces
            .iter()
            .filter(|(_, state)| !state.held.is_empty())
            .filter_map(|(&surface, state)| match state.mapping {
                Mapping::Output(origin) => Some((surface, origin, &state.held)),
                Mapping::Unmapped | Mapping::ScaledOutput(_) | Mapping::Window => None,
            })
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
            // Scaled to its own size, a surface is shown exactly as mapped
            // unscaled: upstream's `MapSurfaceToOutput` is its scaled mapping
            // with the surface's size as the target, and its compositor
            // copies such a mapping's pixels unscaled (ironrdp-egfx 0.5.0
            // `Compositor::map_surface` and `materialize`; task 4.2 fix
            // round). A host that confirmed the 10.7 capabilities may map
            // with this command, since 1-1 does not set their
            // SCALEDMAP_DISABLE flag (MS-RDPEGFX 2.2.3.10).
            GfxPdu::MapSurfaceToScaledOutput(map) if self.at_its_size(map) => self.map(
                map.surface_id,
                Mapping::Output(OutputPoint {
                    x: map.output_origin_x,
                    y: map.output_origin_y,
                }),
            ),
            GfxPdu::MapSurfaceToScaledOutput(map) => match scaled_area(map) {
                Some(area) => self.map(map.surface_id, Mapping::ScaledOutput(area)),
                None => self.map(map.surface_id, Mapping::Unmapped),
            },
            GfxPdu::MapSurfaceToWindow(_) | GfxPdu::MapSurfaceToScaledWindow(_) => {
                if let Some(surface) = self.moved(pdu) {
                    self.map(surface.0, Mapping::Window);
                }
            }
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

    /// Whether scaled mapping `map` shows a known surface at its own size.
    fn at_its_size(&self, map: &MapSurfaceToScaledOutputPdu) -> bool {
        self.size(map.surface_id).is_some_and(|size| {
            map.target_width == u32::from(size.width) && map.target_height == u32::from(size.height)
        })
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
fn writes(surface: SurfaceId, rects: Vec<SurfaceRect>) -> Option<Write> {
    (!rects.is_empty()).then_some(Write { surface, rects })
}

/// The pixels of the wire rectangle `rect` inside a surface of `size`;
/// `None` when inverted or nothing remains.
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

/// The output rectangle of `width` by `height` pixels at `origin`.
/// Saturating sums are exact enough here: such an edge is past every
/// output. `None` is not reachable (a sum does not fall below the origin).
fn output_rect(origin: OutputPoint, width: u32, height: u32) -> Option<OutputRect> {
    OutputRect::new(
        origin.x,
        origin.y,
        origin.x.saturating_add(width),
        origin.y.saturating_add(height),
    )
}

/// The output rectangle of a surface of `size` at `origin`.
fn placed_area(origin: OutputPoint, size: Size) -> Option<OutputRect> {
    output_rect(origin, u32::from(size.width), u32::from(size.height))
}

/// The output rectangle of `rect` of a surface at `origin`.
pub fn placed_rect(origin: OutputPoint, rect: SurfaceRect) -> Option<OutputRect> {
    let at = |base: u32, edge: u16| base.saturating_add(u32::from(edge));
    OutputRect::new(
        at(origin.x, rect.left()),
        at(origin.y, rect.top()),
        at(origin.x, rect.right()),
        at(origin.y, rect.bottom()),
    )
}

/// The output rectangle a scaled mapping shows its surface in.
fn scaled_area(map: &MapSurfaceToScaledOutputPdu) -> Option<OutputRect> {
    let origin = OutputPoint {
        x: map.output_origin_x,
        y: map.output_origin_y,
    };
    output_rect(origin, map.target_width, map.target_height)
}

/// The longest output edge upstream's compositor presents a window at
/// (`MAX_OUTPUT_DIM`, private in ironrdp-egfx 0.5.0 `compositor.rs`; re-check
/// on a version change).
const MAX_WINDOW_EDGE: u16 = 32_766;

/// The pixel bytes upstream's compositor holds at most (`MAX_COMPOSITOR_BYTES`,
/// private in ironrdp-egfx 0.5.0 `compositor.rs`; re-check on a version change).
const COMPOSITOR_BYTES: usize = 256 * 1024 * 1024;

/// Whether upstream's compositor takes a window mapping of a surface of
/// `size`: the top-left `mapped` area is not empty and lies within the
/// surface, and the window's `target` size is one it can allocate
/// (ironrdp-egfx 0.5.0 `WindowMapping::new`; re-check on a version change).
fn window_taken(size: Size, mapped: (u32, u32), target: (u32, u32)) -> bool {
    let within =
        |value: u32, edge: u16| u16::try_from(value).is_ok_and(|value| (1..=edge).contains(&value));
    let target_fits = match (u16::try_from(target.0), u16::try_from(target.1)) {
        (Ok(width), Ok(height)) => {
            (1..=MAX_WINDOW_EDGE).contains(&width)
                && (1..=MAX_WINDOW_EDGE).contains(&height)
                && usize::from(width) * usize::from(height) * 4 <= COMPOSITOR_BYTES
        }
        _ => false,
    };
    within(mapped.0, size.width) && within(mapped.1, size.height) && target_fits
}

/// Whether two output rectangles share a pixel.
pub fn meets(a: OutputRect, b: OutputRect) -> bool {
    a.left().max(b.left()) < a.right().min(b.right())
        && a.top().max(b.top()) < a.bottom().min(b.bottom())
}

#[cfg(test)]
mod tests;

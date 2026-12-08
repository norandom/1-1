//! The three-way differential of the tap's GPU mode (spec
//! rdp-h264-zero-copy, task 3.7; design "GfxTap", Validation): the same
//! channel payloads go to (a) an upstream client alone, (b) a tap that
//! converts every picture on the CPU, and (c) a tap that sends AVC420
//! pictures to a session's frame store, whose damage, pictures and held
//! region it writes as the session does (`session::write_store_section`).
//!
//! After every step: (a) and (b) are equal in everything (the two-way
//! harness's [`Outcome`]); (c) gives the same replies, decoder calls and
//! drop count; and what (c)'s session shows (its store, rendered by the
//! render side) is (a)'s image, byte for byte. After (c) leaves the GPU and
//! its surfaces are shown again, its own image is (a)'s too.
//!
//! The render side is the CPU model of task 3.4, so the test runs without a
//! GPU and in CI, or the render thread's real passes where a GPU can build
//! them ([`Render::Gpu`]).
//!
//! (c) can also own a hardware decoder of surfaces (task 7.2,
//! [`ThreeWay::with_surfaces`]): the fake's pictures handed over as decoder
//! surfaces, which the render side imports as the platform does today
//! (failing, so they are drawn from their downloads) or as a working import
//! does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::decode::DecoderResult;
use ironrdp_pdu::geometry::InclusiveRectangle;

use super::{Advertised, CHANNEL_ID, Composited, Fake, Observed, Outcome, Pixels, picture_decoder};
use crate::rdp::codec_policy::{CodecErrorPolicy, CodecPolicy};
use crate::rdp::egfx::tap::{DecoderKind, GfxTap, PictureSink, Unpaid};
use crate::rdp::h264::hardware::DecoderFailed;
use crate::rdp::h264::picture::{
    GpuExit, PictureChoice, PictureDecoder, PictureOutput, PictureReason,
};
use crate::renderer::gpu::stand_in::{GpuImports, GpuServer};
use crate::renderer::native_layer::Wake;
use crate::renderer::picture::{OutputRect, Picture, PicturePath, SurfaceRect};
use crate::renderer::region::{OutputRegion, Region};
use crate::renderer::session_picture::model::{ModelImports, ModelSession};
use crate::renderer::session_picture::testing::{FakeSurface, nv12};
use crate::renderer::shared_frame::{ReadBackError, SharedFrame};
use crate::store::connections::GraphicsChoice;

/// The longest a test waits for the render side to show what it asked for;
/// far above any answer, far below a hang.
const SHOWN_WAIT: Duration = Duration::from_secs(10);

/// What renders (c)'s frame store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Render {
    /// The CPU model on a thread of its own, taking on every ring of the
    /// store's wake and answering read-backs, as the render thread does.
    Model,
    /// The CPU model without a thread: a read-back waits for nothing and
    /// times out; the test takes when it looks.
    Silent,
    /// The render thread's real passes on this machine's GPU.
    Gpu,
}

/// The CPU model, shared by its thread and the test.
struct ModelSide {
    session: Arc<Mutex<ModelSession>>,
    wake: Arc<Wake>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ModelSide {
    fn start(store: &Arc<SharedFrame>, serving: Render, session: ModelSession) -> Self {
        let wake = Arc::new(Wake::default());
        store.set_wake(Arc::clone(&wake));
        let session = Arc::new(Mutex::new(session));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = (serving == Render::Model).then(|| {
            let (store, wake, stop, session) = (
                Arc::clone(store),
                Arc::clone(&wake),
                Arc::clone(&stop),
                Arc::clone(&session),
            );
            thread::spawn(move || {
                let mut seen = 0;
                while !stop.load(Ordering::Acquire) {
                    lock(&session)
                        .take(&store)
                        .expect("the model takes AVC420 only");
                    seen = wake.wait(seen, Duration::from_millis(20));
                }
            })
        });
        Self {
            session,
            wake,
            stop,
            thread,
        }
    }

    /// Ends the thread, as the render thread ends: read-backs filed from now
    /// on fail with `NoRenderer` (the tests end it while none waits).
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the model's thread does not panic");
        }
        self.wake.end();
    }
}

impl Drop for ModelSide {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            let joined = thread.join();
            if !thread::panicking() {
                joined.expect("the model's thread does not panic");
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum RenderSide {
    Model(ModelSide),
    /// Kept for its drop too, which ends it.
    Gpu(GpuServer),
}

/// How the render side imports the surfaces of (c)'s hardware decoder
/// (tasks 7.2 and 8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceImports {
    /// As the platform does with a surface without a handle: the import
    /// fails, the store records it, and the surfaces are drawn from their
    /// downloads.
    AsThePlatform,
    /// As a working import: the model draws what the download converts to,
    /// the render thread's passes import by upload.
    Working,
    /// Windows, the render thread's passes only: the surfaces carry a
    /// handle that opens on no device (a file's NT handle), which the
    /// platform's import tries and fails on (task 8.3). The model cannot
    /// tell such a handle from a decoder's, which it takes as imported.
    #[cfg(windows)]
    Unopenable,
}

/// What (c)'s decoder hands over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decoding {
    /// The fake's planes, as the decoders of `rdp-terminal-graphics`.
    Planes,
    /// A hardware decoder's surfaces, imported as this says, from a pool
    /// that behaves as this says.
    Surfaces(SurfaceImports, Pool),
}

/// A hardware decoder that hands over surfaces, standing in for a
/// platform's (task 7.2): the planes of the decoder it wraps, as NV12, in a
/// surface whose download gives them back, without a handle or, for
/// [`SurfaceImports::Unopenable`], with one that opens nowhere; asked for
/// planes, it hands over those planes from the next access unit on. It logs
/// what it handed over for each access unit it decoded.
struct SurfaceDecoder {
    planes: Box<dyn PictureDecoder>,
    output: PictureOutput,
    imports: SurfaceImports,
    handed_over: Arc<Mutex<Vec<PictureOutput>>>,
    pool: Pool,
    decoded: usize,
}

/// How the stand-in's pool of surfaces behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pool {
    /// Never runs dry.
    Ample,
    /// Runs dry for every second picture, which goes as planes, as the
    /// Windows decoder hands a picture over when its pool is full (task 8.2):
    /// the two views of an AVC444 update come one of each kind.
    DryEveryOther,
}

impl SurfaceDecoder {
    /// A surface of `frame`'s planes, with a handle as `self.imports` says.
    fn surface(&self, frame: &crate::renderer::yuv::YuvFrame) -> FakeSurface {
        let surface = FakeSurface::new(nv12(frame));
        match self.imports {
            SurfaceImports::AsThePlatform | SurfaceImports::Working => surface,
            #[cfg(windows)]
            SurfaceImports::Unopenable => {
                surface.with_handle(crate::renderer::import::dx12::test_handle())
            }
        }
    }
}

impl PictureDecoder for SurfaceDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        self.decoded += 1;
        let dry = self.pool == Pool::DryEveryOther && self.decoded.is_multiple_of(2);
        let picture = match (self.output, self.planes.decode(access_unit)?) {
            (PictureOutput::Surfaces, Picture::Planes(frame)) if !dry => {
                Picture::Surface(Box::new(self.surface(&frame)))
            }
            (_, picture) => picture,
        };
        lock(&self.handed_over).push(self.output);
        Ok(picture)
    }

    fn name(&self) -> &str {
        "Test hardware decoder"
    }

    fn output(&self) -> PictureOutput {
        self.output
    }

    fn use_planes(&mut self) -> PictureOutput {
        self.output = PictureOutput::Planes;
        self.output
    }

    fn wait_until_ready(&mut self) -> bool {
        self.planes.wait_until_ready()
    }

    fn reset(&mut self) {
        self.planes.reset();
    }
}

/// What shows (c)'s session (task 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Display {
    /// Its frame store, rendered by the render side.
    Store,
    /// The canvas: the session's own image.
    Canvas,
}

/// Whether a step checks what (c)'s session shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// It must be upstream alone's image.
    Upstream,
    NotChecked,
}

/// What one step gave on the direct side and on the GPU tap's.
#[derive(Debug)]
pub(crate) struct ThreeStep {
    pub(crate) direct: Outcome,
    pub(crate) gpu: Outcome,
}

/// The three sides and (c)'s frame store and render side.
pub(crate) struct ThreeWay {
    direct: GraphicsPipelineClient,
    direct_observed: Observed,
    cpu: GfxTap,
    cpu_observed: Observed,
    gpu: GfxTap,
    gpu_observed: Observed,
    store: Option<Arc<SharedFrame>>,
    render: RenderSide,
    policy: Arc<CodecErrorPolicy>,
    /// The session loop's surface size and delivered surface.
    size: (u16, u16),
    delivered: Option<(u16, u16)>,
    /// Pushes the store refused.
    pub(crate) refusals: usize,
    /// Whether the store refuses the next push of pictures.
    refuse_next: Refusal,
    display: Display,
    /// What (c)'s hardware decoder handed over per access unit; empty for
    /// a decoder of planes.
    handed_over: Arc<Mutex<Vec<PictureOutput>>>,
}

/// A push the store is made to refuse, to follow the tap's handling of a
/// broken contract (the tap asks room for every picture, so the store never
/// refuses on its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    None,
    Next,
}

impl ThreeWay {
    /// The three sides with the same fake decoder, advertising 1-1's AVC420
    /// sets, (c) rendered by `render`; `None`, with the reason printed, for
    /// [`Render::Gpu`] without a GPU that can build the render loop.
    pub(crate) fn new(fake: Fake, render: Render) -> Option<Self> {
        Self::decoding(fake, render, Decoding::Planes, GraphicsChoice::Avc420)
    }

    /// [`Self::new`], (c) owning a hardware decoder of surfaces (task 7.2),
    /// which the render side imports as `imports` says; the path in effect
    /// starts as no copy. (a) and (b) keep the fake's planes: the surfaces'
    /// downloads give the same samples.
    pub(crate) fn with_surfaces(
        fake: Fake,
        render: Render,
        imports: SurfaceImports,
    ) -> Option<Self> {
        Self::decoding(
            fake,
            render,
            Decoding::Surfaces(imports, Pool::Ample),
            GraphicsChoice::Avc420,
        )
    }

    /// [`Self::new`] for a host set to AVC444 (task 4.2): the three sides
    /// advertise 1-1's AVC444 sets, and (c)'s counters accept AVC444.
    pub(crate) fn avc444(fake: Fake, render: Render) -> Option<Self> {
        Self::decoding(fake, render, Decoding::Planes, GraphicsChoice::Avc444)
    }

    /// [`Self::with_surfaces`] for a host set to AVC444 (task 4.2).
    pub(crate) fn avc444_with_surfaces(
        fake: Fake,
        render: Render,
        imports: SurfaceImports,
    ) -> Option<Self> {
        Self::decoding(
            fake,
            render,
            Decoding::Surfaces(imports, Pool::Ample),
            GraphicsChoice::Avc444,
        )
    }

    /// [`Self::avc444_with_surfaces`] whose decoder's pool runs dry for
    /// every second picture, which it hands over as planes: an update's two
    /// views come one as a surface, one as planes.
    pub(crate) fn avc444_with_a_dry_pool(
        fake: Fake,
        render: Render,
        imports: SurfaceImports,
    ) -> Option<Self> {
        Self::decoding(
            fake,
            render,
            Decoding::Surfaces(imports, Pool::DryEveryOther),
            GraphicsChoice::Avc444,
        )
    }

    fn decoding(
        fake: Fake,
        render: Render,
        decoding: Decoding,
        choice: GraphicsChoice,
    ) -> Option<Self> {
        let advertised = Advertised::Policy(choice);
        let (direct_observed, cpu_observed, gpu_observed) =
            (Observed::new(), Observed::new(), Observed::new());
        let (width, height) = super::INITIAL_IMAGE;
        let store = SharedFrame::new(u32::from(width), u32::from(height));
        let (model_imports, gpu_imports) = match decoding {
            Decoding::Planes | Decoding::Surfaces(SurfaceImports::AsThePlatform, _) => {
                (ModelImports::AsThePlatform, GpuImports::AsThePlatform)
            }
            Decoding::Surfaces(SurfaceImports::Working, _) => {
                (ModelImports::Working, GpuImports::ByUpload)
            }
            #[cfg(windows)]
            Decoding::Surfaces(SurfaceImports::Unopenable, _) => {
                assert_eq!(render, Render::Gpu, "the model cannot fail such an import");
                (ModelImports::AsThePlatform, GpuImports::AsThePlatform)
            }
        };
        let render = match render {
            Render::Model | Render::Silent => RenderSide::Model(ModelSide::start(
                &store,
                render,
                ModelSession::importing(model_imports),
            )),
            Render::Gpu => RenderSide::Gpu(GpuServer::importing(&store, gpu_imports)?),
        };
        let planes = picture_decoder(Box::new(gpu_observed.decoder(fake)));
        let handed_over = Arc::new(Mutex::new(Vec::new()));
        let (gpu_decoder, path) = match decoding {
            Decoding::Planes => (planes, PicturePath::GpuConversion),
            Decoding::Surfaces(imports, pool) => (
                Box::new(SurfaceDecoder {
                    planes,
                    output: PictureOutput::Surfaces,
                    imports,
                    handed_over: Arc::clone(&handed_over),
                    pool,
                    decoded: 0,
                }) as Box<dyn PictureDecoder>,
                PicturePath::NoCopy,
            ),
        };
        let policy = Arc::new(
            CodecErrorPolicy::for_codecs(CodecPolicy::new(choice)).with_picture(Some(
                PictureChoice {
                    path,
                    reason: PictureReason::Requested,
                },
            )),
        );
        let direct = GraphicsPipelineClient::new(
            direct_observed.handler(Default::default(), advertised),
            Some(Box::new(direct_observed.decoder(fake))),
        );
        let cpu = GfxTap::new(
            |codec| cpu_observed.handler(codec, advertised),
            Some(picture_decoder(Box::new(cpu_observed.decoder(fake)))),
            None,
        );
        let gpu = GfxTap::new(
            |codec| gpu_observed.handler(codec, advertised),
            Some(gpu_decoder),
            Some(PictureSink::new(
                Arc::downgrade(&store),
                Arc::clone(&policy),
            )),
        );
        Some(Self {
            direct,
            direct_observed,
            cpu,
            cpu_observed,
            gpu,
            gpu_observed,
            store: Some(store),
            render,
            policy,
            size: (width, height),
            delivered: None,
            refusals: 0,
            refuse_next: Refusal::None,
            display: Display::Store,
            handed_over,
        })
    }

    /// The channel opens on all three.
    pub(crate) fn start(&mut self) -> ThreeStep {
        use ironrdp_dvc::DvcProcessor as _;
        let direct = self.direct.start(CHANNEL_ID);
        let cpu = self.cpu.start(CHANNEL_ID);
        let gpu = self.gpu.start(CHANNEL_ID);
        self.step(direct, cpu, gpu, Shown::Upstream)
    }

    /// One message of the server on all three; asserts the three-way
    /// equalities.
    #[track_caller]
    pub(crate) fn send(&mut self, payload: &[u8]) -> ThreeStep {
        use ironrdp_dvc::DvcProcessor as _;
        let direct = self.direct.process(CHANNEL_ID, payload);
        let cpu = self.cpu.process(CHANNEL_ID, payload);
        let gpu = self.gpu.process(CHANNEL_ID, payload);
        self.step(direct, cpu, gpu, Shown::Upstream)
    }

    /// [`Self::send`], with the time each side took to process the message
    /// (upstream alone, the tap on the CPU, the GPU tap); presenting and the
    /// render side are not timed.
    #[track_caller]
    pub(crate) fn send_timed(&mut self, payload: &[u8]) -> (ThreeStep, [Duration; 3]) {
        use ironrdp_dvc::DvcProcessor as _;
        let started = std::time::Instant::now();
        let direct = self.direct.process(CHANNEL_ID, payload);
        let direct_time = started.elapsed();
        let started = std::time::Instant::now();
        let cpu = self.cpu.process(CHANNEL_ID, payload);
        let cpu_time = started.elapsed();
        let started = std::time::Instant::now();
        let gpu = self.gpu.process(CHANNEL_ID, payload);
        let gpu_time = started.elapsed();
        (
            self.step(direct, cpu, gpu, Shown::Upstream),
            [direct_time, cpu_time, gpu_time],
        )
    }

    /// [`Self::send`] after (c) lost pixels it could not pay back (a
    /// read-back failed, the store is gone): what it shows is not checked,
    /// everything else is.
    #[track_caller]
    pub(crate) fn send_after_loss(&mut self, payload: &[u8]) -> ThreeStep {
        use ironrdp_dvc::DvcProcessor as _;
        let direct = self.direct.process(CHANNEL_ID, payload);
        let cpu = self.cpu.process(CHANNEL_ID, payload);
        let gpu = self.gpu.process(CHANNEL_ID, payload);
        self.step(direct, cpu, gpu, Shown::NotChecked)
    }

    #[track_caller]
    fn step(
        &mut self,
        direct: ironrdp_pdu::PduResult<Vec<ironrdp_dvc::DvcMessage>>,
        cpu: ironrdp_pdu::PduResult<Vec<ironrdp_dvc::DvcMessage>>,
        gpu: ironrdp_pdu::PduResult<Vec<ironrdp_dvc::DvcMessage>>,
        shown: Shown,
    ) -> ThreeStep {
        let dropped = (
            self.direct.dropped_updates(),
            self.cpu.dropped_updates(),
            self.gpu.dropped_updates(),
        );
        let direct = self
            .direct_observed
            .outcome(direct, &mut self.direct, dropped.0);
        let cpu = self
            .cpu_observed
            .outcome(cpu, self.cpu.pipeline_mut(), dropped.1);
        let gpu = self
            .gpu_observed
            .outcome(gpu, self.gpu.pipeline_mut(), dropped.2);
        assert_eq!(
            direct, cpu,
            "the tap on the CPU differs from upstream alone"
        );
        assert_eq!(direct.replies, gpu.replies, "the GPU tap's replies");
        assert_eq!(
            direct.decoder_calls, gpu.decoder_calls,
            "the GPU tap's decoder calls"
        );
        assert_eq!(direct.dropped, gpu.dropped, "the GPU tap's drops");
        assert_eq!(direct.composited.size, gpu.composited.size);
        if self.display == Display::Canvas {
            if shown == Shown::Upstream {
                assert_eq!(
                    gpu.composited.image, direct.composited.image,
                    "what the GPU tap's session shows on the canvas differs from upstream \
                     alone's image"
                );
            }
            return ThreeStep { direct, gpu };
        }
        self.present(&gpu.composited);
        // Until the first present of a surface (after a reset), the session
        // keeps showing what it showed: nothing to compare yet.
        let presented = self.delivered == Some(self.size);
        if shown == Shown::Upstream && presented {
            let session = Pixels(self.shown());
            if session != direct.composited.image {
                let width = usize::from(self.size.0);
                let at = session
                    .0
                    .chunks(4)
                    .zip(direct.composited.image.0.chunks(4))
                    .position(|(shown, upstream)| shown != upstream);
                let place = at.map(|at| (at % width.max(1), at / width.max(1)));
                let values = at.map(|at| {
                    (
                        &session.0[at * 4..at * 4 + 4],
                        &direct.composited.image.0[at * 4..at * 4 + 4],
                    )
                });
                let count = session
                    .0
                    .chunks(4)
                    .zip(direct.composited.image.0.chunks(4))
                    .filter(|(shown, upstream)| shown != upstream)
                    .count();
                assert_eq!(
                    session, direct.composited.image,
                    "what the GPU tap's session shows differs from upstream alone's image, \
                     first at (x, y) = {place:?} (shown, upstream) {values:?}, {count} pixels"
                );
            }
        }
        ThreeStep { direct, gpu }
    }

    /// What the session loop does with (c)'s composite: plans the damage
    /// (a reset presents the whole surface again) and writes it with the
    /// tap's pictures and held region in one section of the store, or the
    /// pictures alone when nothing was composited.
    fn present(&mut self, composited: &Composited) {
        let Some(store) = &self.store else {
            return;
        };
        let image = &self.gpu_observed.image;
        let surface = (image.width(), image.height());
        if composited.reset || surface != self.size {
            self.delivered = None;
        }
        self.size = surface;
        let regions: Vec<InclusiveRectangle> = composited.region.iter().cloned().collect();
        let plan = crate::rdp::frame_batch::plan_batch(&regions, surface, self.delivered);
        if plan.is_some() {
            self.delivered = Some(surface);
        }
        let mut pictures = self.gpu.take_pictures();
        // A refusal as the store gives it: the section sets the held region
        // without the pictures, which come back.
        let mut refused = None;
        if self.refuse_next == Refusal::Next
            && let Some(taken) = pictures.as_mut().filter(|taken| !taken.ops.is_empty())
        {
            self.refuse_next = Refusal::None;
            refused = Some(crate::renderer::shared_frame::QueueFull {
                ops: std::mem::take(&mut taken.ops),
                held: taken.held.clone(),
            });
        }
        let written = match (&plan, pictures) {
            (Some(plan), pictures) => {
                crate::rdp::session::write_store_section(store, image, Some(plan), None, pictures)
            }
            (None, Some(pictures)) => {
                crate::rdp::session::write_store_section(store, image, None, None, Some(pictures))
            }
            (None, None) => None,
        };
        let refused = refused.or(written);
        if let Some(refused) = refused {
            self.refusals += 1;
            self.gpu
                .pictures_refused(refused)
                .expect("the pay-back reaches upstream");
        }
    }

    /// What (c)'s session shows now: its GPU picture as the render side
    /// has it after taking everything written, or the store's whole frame
    /// while no picture exists (the shared texture).
    pub(crate) fn shown(&mut self) -> Vec<u8> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        match &self.render {
            RenderSide::Model(model) => {
                let mut session = lock(&model.session);
                session.take(store).expect("the model takes AVC420 only");
                match session.picture() {
                    Some(picture) => picture.rgba().to_vec(),
                    None => store.take_full().data,
                }
            }
            RenderSide::Gpu(_) => {
                let (width, height) = store.dimensions();
                let whole = OutputRect::new(0, 0, width, height).expect("a frame");
                let region = OutputRegion::from_surfaces(
                    whole,
                    [(
                        crate::renderer::picture::OutputPoint { x: 0, y: 0 },
                        &whole_region(width, height),
                    )],
                );
                match store.read_back(&region, SHOWN_WAIT) {
                    Ok(answer) => answer.into_iter().flat_map(|pixels| pixels.rgba).collect(),
                    Err(ReadBackError::NoPicture) => store.take_full().data,
                    Err(error) => panic!("the render stand-in shows nothing: {error}"),
                }
            }
        }
    }

    /// The model, shared with its thread: while the test holds its lock,
    /// the thread takes nothing (a stalled render side). Steps then must not
    /// look at what is shown ([`Self::send_after_loss`]); `None` on a GPU.
    pub(crate) fn stall_handle(&self) -> Option<Arc<Mutex<ModelSession>>> {
        match &self.render {
            RenderSide::Model(model) => Some(Arc::clone(&model.session)),
            RenderSide::Gpu(_) => None,
        }
    }

    /// The model's renderer ends (the layer failed): read-backs from now on
    /// get `NoRenderer`. What it showed last stays.
    pub(crate) fn end_renderer(&mut self) {
        if let RenderSide::Model(model) = &mut self.render {
            model.stop();
        }
    }

    /// The session drops its store (the canvas took over): the tap's weak
    /// store is gone. Nothing is shown from then on.
    pub(crate) fn drop_store(&mut self) {
        self.end_renderer();
        self.store = None;
    }

    /// The store refuses the next push of pictures.
    pub(crate) fn refuse_next_push(&mut self) {
        self.refuse_next = Refusal::Next;
    }

    /// (c) leaves the GPU, as the session's canvas switch does (task 3.8),
    /// without painting what it paid back into its image: its store goes on
    /// showing.
    pub(crate) fn leave_gpu(&mut self) {
        self.gpu
            .leave_gpu(GpuExit::Canvas)
            .expect("the pay-back reaches upstream");
    }

    /// What the session does when the canvas takes over (task 3.8): (c)
    /// leaves the GPU while its store may still answer, its image gets what
    /// the pay-backs wrote, and the canvas shows that image from now on
    /// (the store is dropped). Gives the image the canvas gets.
    pub(crate) fn use_canvas(&mut self) -> Pixels {
        self.gpu
            .leave_gpu(GpuExit::Canvas)
            .expect("the pay-back reaches upstream");
        self.gpu
            .paint_left(&mut self.gpu_observed.image)
            .expect("the pay-backs paint into the image");
        self.display = Display::Canvas;
        self.drop_store();
        self.session_image()
    }

    /// (c)'s session image: what upstream's compositor gave it, and what a
    /// switch to the canvas painted into it.
    pub(crate) fn session_image(&self) -> Pixels {
        Pixels(self.gpu_observed.image.data().to_vec())
    }

    /// Upstream alone's image after the latest step.
    pub(crate) fn upstream_image(&self) -> Pixels {
        Pixels(self.direct_observed.image.data().to_vec())
    }

    /// After (c) left the GPU, `refresh` (a frame that shows every surface
    /// again, such as one mapping each to where it is) gives (c) the same
    /// image of its own as (a) and (b): its surfaces hold the same pixels.
    #[track_caller]
    pub(crate) fn assert_surfaces_equal(&mut self, refresh: &[u8]) -> ThreeStep {
        let step = self.send(refresh);
        assert_eq!(
            step.gpu.composited.image, step.direct.composited.image,
            "after leaving the GPU, the GPU tap's surfaces differ from upstream alone's"
        );
        step
    }

    /// The GPU tap's counters and details.
    pub(crate) fn policy(&self) -> &CodecErrorPolicy {
        &self.policy
    }

    /// The read-backs the GPU tap asked of its store so far.
    pub(crate) fn read_backs_asked(&self) -> u32 {
        self.gpu.read_backs_asked()
    }

    /// The GPU tap's budget for 4:4:4 pictures on the GPU.
    pub(crate) fn set_avc444_budget(&mut self, bytes: usize) {
        self.gpu.set_avc444_budget(bytes);
    }

    /// Where AVC444 surface `surface_id`'s 4:4:4 picture is in the GPU tap
    /// (task 4.2): on the GPU, in its CPU mode; never both.
    #[track_caller]
    pub(crate) fn avc444_held(&self, surface_id: u16) -> (bool, bool) {
        let held = self.gpu.avc444_held(surface_id);
        assert!(!(held.0 && held.1), "never on both sides");
        held
    }

    /// The surfaces whose 4:4:4 picture the render side holds, the CPU
    /// model's or the render thread's (task 4.2 fix round).
    pub(crate) fn render_avc444_surfaces(&self) -> Vec<u16> {
        match &self.render {
            RenderSide::Model(model) => model
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .avc444_surfaces()
                .into_iter()
                .map(|surface| surface.0)
                .collect(),
            RenderSide::Gpu(gpu) => gpu.avc444_surfaces(),
        }
    }

    /// The model's render side loses its 4:4:4 pictures: their read-backs
    /// fail from now on, those of pixels do not (task 4.2 fix round).
    pub(crate) fn lose_avc444_pictures(&self) {
        if let RenderSide::Model(model) = &self.render {
            model
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .lose_avc444_pictures();
        }
    }

    /// The GPU tap's cap of 4:4:4 pictures on the GPU.
    pub(crate) fn set_avc444_cap(&mut self, pictures: usize) {
        self.gpu.set_avc444_cap(pictures);
    }

    /// The part of AVC444 surface `surface_id` where the GPU tap's 4:4:4
    /// picture still builds on a seed (task 4.2 fix round).
    pub(crate) fn seeded_avc444(&self, surface_id: u16) -> Option<Vec<SurfaceRect>> {
        self.gpu.seeded_avc444(surface_id)
    }

    /// The pixels the GPU tap could not pay back since the last call.
    pub(crate) fn unpaid(&mut self) -> Vec<Unpaid> {
        self.gpu.take_unpaid()
    }

    /// The sizes of the payloads of pictures the GPU tap wrote into its
    /// upstream client since the last call (its pay-backs among them), in
    /// order.
    pub(crate) fn gpu_picture_payloads(&mut self) -> Vec<usize> {
        self.gpu.take_picture_payloads()
    }

    /// What (c)'s hardware decoder handed over for each access unit it
    /// decoded, in order ([`Self::with_surfaces`]; empty otherwise).
    pub(crate) fn handed_over(&self) -> Vec<PictureOutput> {
        lock(&self.handed_over).clone()
    }

    /// (c)'s tap owning its decoder as `kind` says (task 7.3), as the
    /// connection gives it: [`DecoderKind::Ready`] unless set.
    pub(crate) fn of_kind(mut self, kind: DecoderKind) -> Self {
        self.gpu = self.gpu.with_decoder_kind(kind);
        self
    }

    /// The first failure of (c)'s hardware decoder, once (task 7.3).
    pub(crate) fn take_hardware_failure(&mut self) -> Option<DecoderFailed> {
        self.gpu.take_hardware_failure()
    }

    /// (c)'s frame store, while the session has it.
    pub(crate) fn store(&self) -> Option<&Arc<SharedFrame>> {
        self.store.as_ref()
    }

    /// The upstream clients of all three sides, for calls of the
    /// application such as `request_protocol_reset`.
    pub(crate) fn pipelines(&mut self) -> [&mut GraphicsPipelineClient; 3] {
        [
            &mut self.direct,
            self.cpu.pipeline_mut(),
            self.gpu.pipeline_mut(),
        ]
    }
}

/// The whole of a `width` x `height` frame as a region of output pixels.
fn whole_region(width: u32, height: u32) -> Region {
    let mut region = Region::default();
    let edge = |value: u32| u16::try_from(value).expect("a test frame");
    region.add(
        crate::renderer::picture::SurfaceRect::new(0, 0, edge(width), edge(height))
            .expect("a frame"),
    );
    region
}

// The gate of the harness itself: three sides that do nothing differ in
// nothing.
#[test]
fn an_unused_harness_shows_the_initial_image() {
    let mut three = ThreeWay::new(Fake::planes(64, 64), Render::Model).expect("the model");
    let shown = three.shown();
    let (width, height) = super::INITIAL_IMAGE;
    assert_eq!(shown.len(), usize::from(width) * usize::from(height) * 4);
}

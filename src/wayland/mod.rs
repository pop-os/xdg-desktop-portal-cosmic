use cosmic_client_toolkit::screencopy::{
    CaptureCursorSession, CaptureFrame, CaptureOptions, CaptureSession, Capturer, FailureReason,
    Formats, Frame, ScreencopyCursorSessionData, ScreencopyCursorSessionDataExt,
    ScreencopyFrameData, ScreencopyFrameDataExt, ScreencopyHandler, ScreencopySessionData,
    ScreencopySessionDataExt, ScreencopyState,
};
use cosmic_client_toolkit::sctk::dmabuf::{
    DmabufFeedback, DmabufFormat, DmabufHandler, DmabufState,
};
use cosmic_client_toolkit::sctk::output::{OutputHandler, OutputInfo, OutputState};
use cosmic_client_toolkit::sctk::registry::{ProvidesRegistryState, RegistryState};
use cosmic_client_toolkit::sctk::seat::pointer::{PointerEvent, PointerHandler};
use cosmic_client_toolkit::sctk::seat::{self, SeatHandler, SeatState};
use cosmic_client_toolkit::sctk::shm::{Shm, ShmHandler};
use cosmic_client_toolkit::sctk::{self};
use cosmic_client_toolkit::toplevel_info::{ToplevelInfo, ToplevelInfoState};
use cosmic_client_toolkit::workspace::WorkspaceState;
use futures::channel::oneshot;
use futures::stream::{FuturesOrdered, Stream, StreamExt};
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_buffer, wl_output, wl_pointer, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, DispatchError, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use wayland_protocols::ext::workspace::v1::client::ext_workspace_handle_v1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

pub use cosmic_client_toolkit::screencopy::{CaptureSource, Rect};

use crate::buffer;

mod cursor_stream;
pub use cursor_stream::{CursorFrame, CursorStream};
mod gbm_devices;
mod toplevel;
mod workspaces;

fn wl_transform_to_image_orientation(
    transform: wl_output::Transform,
) -> image::metadata::Orientation {
    match transform {
        wl_output::Transform::Normal => image::metadata::Orientation::NoTransforms,
        wl_output::Transform::_90 => image::metadata::Orientation::Rotate90,
        wl_output::Transform::_180 => image::metadata::Orientation::Rotate180,
        wl_output::Transform::_270 => image::metadata::Orientation::Rotate270,
        wl_output::Transform::Flipped => image::metadata::Orientation::FlipHorizontal,
        wl_output::Transform::Flipped90 => image::metadata::Orientation::Rotate90FlipH,
        wl_output::Transform::Flipped180 => image::metadata::Orientation::FlipVertical,
        wl_output::Transform::Flipped270 => image::metadata::Orientation::Rotate270FlipH,
        _ => unreachable!(),
    }
}

#[derive(Clone)]
pub struct DmabufHelper {
    feedback: Arc<DmabufFeedback>,
    gbm_devices: Arc<Mutex<gbm_devices::GbmDevices>>,
}

impl DmabufHelper {
    pub fn feedback(&self) -> &DmabufFeedback {
        &self.feedback
    }

    // TODO: consider scanout flag?
    // Consider tranches in some way?
    #[allow(dead_code)]
    fn feedback_formats(&self) -> impl Iterator<Item = &DmabufFormat> {
        self.feedback
            .tranches()
            .iter()
            .flat_map(|x| x.formats.iter())
            .filter_map(|x| self.feedback.format_table().get(*x as usize))
    }

    #[allow(dead_code)]
    pub fn modifiers_for_format(&self, format: u32) -> impl Iterator<Item = u64> + '_ {
        self.feedback_formats()
            .filter(move |x| x.format == format)
            .map(|x| x.modifier)
    }

    pub fn gbm_devices(&self) -> &Mutex<gbm_devices::GbmDevices> {
        &self.gbm_devices
    }
}

struct WaylandHelperInner {
    conn: wayland_client::Connection,
    outputs: Mutex<Vec<wl_output::WlOutput>>,
    output_infos: Mutex<HashMap<wl_output::WlOutput, OutputInfo>>,
    output_toplevels: Mutex<HashMap<wl_output::WlOutput, Vec<ExtForeignToplevelHandleV1>>>,
    toplevels: Mutex<Vec<ToplevelInfo>>,
    qh: QueueHandle<AppData>,
    capturer: Capturer,
    wl_shm: wl_shm::WlShm,
    dmabuf: Mutex<Option<DmabufHelper>>,
    zwp_dmabuf: Option<ZwpLinuxDmabufV1>,
    // TODO: Handle multiple pointers if multi-seat is ever supported.
    pointer: Mutex<Option<(wl_seat::WlSeat, wl_pointer::WlPointer)>>,
}

#[derive(Clone)]
pub struct WaylandHelper {
    inner: Arc<WaylandHelperInner>,
}

struct AppData {
    wayland_helper: WaylandHelper,
    registry_state: RegistryState,
    screencopy_state: ScreencopyState,
    output_state: OutputState,
    shm_state: Shm,
    dmabuf_state: DmabufState,
    toplevel_info_state: ToplevelInfoState,
    workspace_state: WorkspaceState,
    seat_state: SeatState,
}

impl Drop for AppData {
    fn drop(&mut self) {
        tracing::error!("wayland thread crash; terminating");
        std::process::exit(1);
    }
}

impl AppData {
    pub fn update_output_toplevels(&self) {
        let toplevels = self.toplevel_info_state.toplevels();
        let mut guard = self
            .wayland_helper
            .inner
            .as_ref()
            .output_toplevels
            .lock()
            .unwrap();
        *guard = toplevels
            .filter_map(|info| {
                let o = self.workspace_state.workspace_groups().find_map(|wg| {
                    wg.workspaces
                        .iter()
                        .filter_map(|handle| self.workspace_state.workspace_info(handle))
                        .find_map(|w| {
                            info.workspace
                                .iter()
                                .any(|x| {
                                    x == &w.handle
                                        && w.state.contains(ext_workspace_handle_v1::State::Active)
                                })
                                .then(|| info.output.iter().cloned().collect::<Vec<_>>())
                        })
                })?;

                Some((o, info.foreign_toplevel.clone()))
            })
            .fold(
                std::collections::HashMap::new(),
                |mut map, (outputs, toplevel)| {
                    for o in outputs {
                        map.entry(o).or_default().push(toplevel.clone());
                    }
                    map
                },
            );

        *self.wayland_helper.inner.toplevels.lock().unwrap() =
            self.toplevel_info_state.toplevels().cloned().collect();
    }
}

#[derive(Default)]
struct SessionState {
    formats: Option<Formats>,
    stopped: bool,
    wakers: Vec<std::task::Waker>,
}

struct SessionInner {
    wayland_helper: WaylandHelper,
    capture_session: CaptureSession,
    condvar: Condvar,
    state: Mutex<SessionState>,
}

pub struct Session(Arc<SessionInner>);

impl Session {
    pub fn for_session(session: &CaptureSession) -> Option<Self> {
        session.data::<SessionData>()?.session.upgrade().map(Self)
    }

    fn update<F: FnOnce(&mut SessionState)>(&self, f: F) {
        let mut state = self.0.state.lock().unwrap();
        f(&mut state);
        for waker in std::mem::take(&mut state.wakers) {
            waker.wake();
        }
        self.0.condvar.notify_all();
    }

    /// Wait for the `Formats` to be sent from the compositor for the stream, and run
    /// a callback with the state mutex locked.
    ///
    /// If formats has not been sent, this will wait until it is received. It returns
    /// `None` if the server has sent `stopped`.
    pub async fn wait_for_formats<T, F: FnMut(&Formats) -> T>(&self, mut cb: F) -> Option<T> {
        std::future::poll_fn(|context| {
            let mut state = self.0.state.lock().unwrap();
            if state.stopped {
                std::task::Poll::Ready(None)
            } else if let Some(formats) = &state.formats {
                std::task::Poll::Ready(Some(cb(formats)))
            } else {
                state.wakers.push(context.waker().clone());
                std::task::Poll::Pending
            }
        })
        .await
    }

    /// Capture to `wl_buffer`, blocking until capture either succeeds or fails
    pub async fn capture_wl_buffer(
        &self,
        buffer: &wl_buffer::WlBuffer,
        buffer_damage: &[Rect],
    ) -> Result<Frame, WEnum<FailureReason>> {
        let (sender, receiver) = oneshot::channel();
        self.0.capture_session.capture(
            buffer,
            buffer_damage,
            &self.0.wayland_helper.inner.qh,
            FrameData {
                frame_data: Default::default(),
                sender: Mutex::new(Some(sender)),
            },
        );
        if let Err(err) = self.0.wayland_helper.inner.conn.flush() {
            tracing::error!("wayland flush: {}", err);
        }

        // TODO: wait for server to release buffer?
        // Assume stopped if frame is dropped without `ready` or `failed`
        // - This can happen if the session object has already been destroyed
        //   when the frame is created.
        receiver
            .await
            .unwrap_or(Err(WEnum::Value(FailureReason::Stopped)))
    }

    pub fn is_stopped(&self) -> bool {
        self.0.state.lock().unwrap().stopped
    }
}

struct CursorSessionInner {
    capture_session: CaptureSession,
    _capture_cursor_session: CaptureCursorSession,
    cursor_entered: AtomicBool,
    // Pack x and y into a single atomic
    cursor_position: AtomicU64,
    cursor_hotspot: AtomicU64,
}

pub struct CursorSession(Arc<CursorSessionInner>);

impl CursorSession {
    pub fn cursor_entered(&self) -> bool {
        self.0.cursor_entered.load(Ordering::Relaxed)
    }

    pub fn cursor_position(&self) -> (i32, i32) {
        let value = self.0.cursor_position.load(Ordering::Relaxed).to_ne_bytes();
        let x = i32::from_ne_bytes(value[..4].try_into().unwrap());
        let y = i32::from_ne_bytes(value[4..].try_into().unwrap());
        (x, y)
    }

    fn cursor_hotspot(&self) -> (i32, i32) {
        let value = self.0.cursor_hotspot.load(Ordering::Relaxed).to_ne_bytes();
        let x = i32::from_ne_bytes(value[..4].try_into().unwrap());
        let y = i32::from_ne_bytes(value[4..].try_into().unwrap());
        (x, y)
    }
}

impl WaylandHelper {
    pub fn new(conn: wayland_client::Connection) -> Self {
        // XXX unwrap
        let (globals, mut event_queue) = registry_queue_init(&conn).unwrap();
        let qh = event_queue.handle();
        let registry_state = RegistryState::new(&globals);
        let screencopy_state = ScreencopyState::new(&globals, &qh);
        let shm_state = Shm::bind(&globals, &qh).unwrap();
        let zwp_dmabuf = globals.bind(&qh, 4..=4, sctk::globals::GlobalData).ok();
        let wayland_helper = WaylandHelper {
            inner: Arc::new(WaylandHelperInner {
                conn,
                outputs: Mutex::new(Vec::new()),
                output_infos: Mutex::new(HashMap::new()),
                output_toplevels: Mutex::new(HashMap::new()),
                toplevels: Mutex::new(Vec::new()),
                qh: qh.clone(),
                capturer: screencopy_state.capturer().clone(),
                wl_shm: shm_state.wl_shm().clone(),
                dmabuf: Mutex::new(None),
                zwp_dmabuf,
                pointer: Mutex::new(None),
            }),
        };
        let dmabuf_state = DmabufState::new(&globals, &qh);
        let _ = dmabuf_state.get_default_feedback(&qh);
        let mut data = AppData {
            // XXX must be before workspace and toplevel_info
            output_state: OutputState::new(&globals, &qh),
            shm_state,
            wayland_helper: wayland_helper.clone(),
            screencopy_state,
            dmabuf_state,
            // XXX must be before toplevel_info
            workspace_state: WorkspaceState::new(&registry_state, &qh),
            toplevel_info_state: ToplevelInfoState::new(&registry_state, &qh),
            registry_state,
            seat_state: SeatState::new(&globals, &qh),
        };
        event_queue.flush().unwrap();

        event_queue.roundtrip(&mut data).unwrap();

        // iced's event loop reads this connection's socket on its own thread and can queue events
        // for this queue at any moment. A thread in `blocking_dispatch` isn't woken by that and can
        // sleep with an event pending, so wait on the queue's waker, which that read wakes.
        thread::spawn(move || {
            loop {
                let result = futures::executor::block_on(std::future::poll_fn(|cx| {
                    let result = event_queue.poll_dispatch_pending(cx, &mut data);
                    // Handlers send requests, and this replaces the flush `blocking_dispatch` did.
                    if let Err(err) = event_queue.flush() {
                        tracing::error!("wayland flush: {}", err);
                    }
                    result
                }));
                match result {
                    Ok(never) => match never {},
                    // The connection is still usable; skip the malformed message
                    Err(err @ DispatchError::BadMessage { .. }) => {
                        tracing::error!("wayland dispatch: {}", err);
                    }
                    // Protocol or I/O error; the connection is unusable
                    Err(err) => panic!("wayland dispatch: {}", err),
                }
            }
        });

        wayland_helper
    }

    pub fn dmabuf(&self) -> Option<DmabufHelper> {
        self.inner.dmabuf.lock().unwrap().clone()
    }

    pub fn outputs(&self) -> Vec<wl_output::WlOutput> {
        // TODO Good way to avoid allocation?
        self.inner.outputs.lock().unwrap().clone()
    }

    pub fn toplevels(&self) -> Vec<ToplevelInfo> {
        self.inner.toplevels.lock().unwrap().clone()
    }

    pub fn output_info(&self, output: &wl_output::WlOutput) -> Option<OutputInfo> {
        self.inner.output_infos.lock().unwrap().get(output).cloned()
    }

    pub fn output_for_name(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.inner
            .output_infos
            .lock()
            .unwrap()
            .iter()
            .find(|(_, v)| v.name.as_deref() == Some(name))
            .map(|(output, _)| output.clone())
    }

    fn set_output_info(&self, output: &wl_output::WlOutput, output_info_opt: Option<OutputInfo>) {
        let mut output_infos = self.inner.output_infos.lock().unwrap();
        match output_info_opt {
            Some(output_info) => {
                output_infos.insert(output.clone(), output_info);
            }
            None => {
                output_infos.remove(output);
            }
        }
    }

    pub fn capture_output_toplevels_shm<'a>(
        &'a self,
        output: &wl_output::WlOutput,
        overlay_cursor: bool,
    ) -> impl Stream<Item = ShmImage<OwnedFd>> + 'a {
        // get the active workspace for this output
        // get the toplevels for that workspace
        // capture each toplevel

        let toplevels = self
            .inner
            .output_toplevels
            .lock()
            .unwrap()
            .get(output)
            .cloned()
            .unwrap_or_default();

        toplevels
            .into_iter()
            .map(|foreign_toplevel| {
                let source = CaptureSource::Toplevel(foreign_toplevel.clone());
                self.capture_source_shm(source, overlay_cursor)
            })
            .collect::<FuturesOrdered<_>>()
            .filter_map(|x| async { x })
    }

    pub fn capture_source_session(&self, source: CaptureSource, overlay_cursor: bool) -> Session {
        Session(Arc::new_cyclic(|weak_session| {
            let options = if overlay_cursor {
                CaptureOptions::PaintCursors
            } else {
                CaptureOptions::empty()
            };
            // Unwrap: cosmic-comp should always support this capture
            let capture_session = self
                .inner
                .capturer
                .create_session(
                    &source,
                    options,
                    &self.inner.qh,
                    SessionData {
                        session: weak_session.clone(),
                        session_data: Default::default(),
                    },
                )
                .unwrap();

            self.inner.conn.flush().unwrap();

            SessionInner {
                wayland_helper: self.clone(),
                capture_session,
                condvar: Condvar::new(),
                state: Default::default(),
            }
        }))
    }

    pub async fn capture_source_shm(
        &self,
        source: CaptureSource,
        overlay_cursor: bool,
    ) -> Option<ShmImage<OwnedFd>> {
        // XXX error type?

        let session = self.capture_source_session(source, overlay_cursor);

        // TODO: Check that format has been advertised in `Formats`
        let (width, height) = session
            .wait_for_formats(|formats| formats.buffer_size)
            .await?;

        let fd = buffer::create_memfd(width, height).ok()?;
        let buffer =
            self.create_shm_buffer(&fd, width, height, width * 4, wl_shm::Format::Abgr8888);

        let damage = &[Rect {
            x: 0,
            y: 0,
            width: width as i32,
            height: height as i32,
        }];
        let res = session.capture_wl_buffer(&buffer, damage).await;
        buffer.destroy();

        if let Ok(frame) = res {
            let transform = match frame.transform {
                WEnum::Value(value) => value,
                WEnum::Unknown(value) => panic!("invalid capture transform: {}", value),
            };
            Some(ShmImage {
                fd,
                width,
                height,
                transform,
            })
        } else {
            None
        }
    }

    pub fn capture_source_cursor_session(
        &self,
        source: CaptureSource,
    ) -> Option<(CursorSession, cursor_stream::CursorStream)> {
        let pointer = self.inner.pointer.lock().unwrap();
        let (_, pointer) = pointer.as_ref()?;

        let cursor_session = CursorSession(Arc::new_cyclic(|weak_session| {
            let capture_cursor_session = self
                .inner
                .capturer
                .create_cursor_session(
                    &source,
                    pointer,
                    &self.inner.qh,
                    CursorSessionData {
                        session: weak_session.clone(),
                        session_data: ScreencopyCursorSessionData::default(),
                    },
                )
                .unwrap();

            let capture_session = capture_cursor_session
                .capture_session(
                    &self.inner.qh,
                    CursorCaptureSessionData {
                        session_data: ScreencopySessionData::default(),
                        waker: Mutex::new(None),
                        formats: Mutex::new(None),
                    },
                )
                .unwrap();

            CursorSessionInner {
                capture_session,
                _capture_cursor_session: capture_cursor_session,
                cursor_entered: AtomicBool::new(false),
                cursor_position: AtomicU64::new(0),
                cursor_hotspot: AtomicU64::new(0),
            }
        }));

        let cursor_stream = cursor_stream::CursorStream::new(
            &cursor_session,
            &cursor_session.0.capture_session,
            self,
        );

        Some((cursor_session, cursor_stream))
    }

    pub fn create_shm_buffer<Fd: AsFd>(
        &self,
        fd: &Fd,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> wl_buffer::WlBuffer {
        let pool = self.inner.wl_shm.create_pool(
            fd.as_fd(),
            stride as i32 * height as i32,
            &self.inner.qh,
            (),
        );
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            &self.inner.qh,
            (),
        );

        pool.destroy();

        buffer
    }

    pub fn create_dmabuf_buffer<Fd: AsFd>(
        &self,
        dmabuf: &buffer::Dmabuf<Fd>,
    ) -> wl_buffer::WlBuffer {
        // TODO ensure dmabuf is valid format with right number of planes?
        // - params.add can raise protocol error
        let zwp_dmabuf = self.inner.zwp_dmabuf.as_ref().unwrap_or_else(|| {
            panic!("zwp_linux_dmabuf_v1 not available on this compositor");
        });
        let params = zwp_dmabuf.create_params(&self.inner.qh, sctk::globals::GlobalData);
        let modifier = u64::from(dmabuf.modifier);
        let modifier_hi = (modifier >> 32) as u32;
        let modifier_lo = (modifier & 0xffffffff) as u32;
        for (i, plane) in dmabuf.planes.iter().enumerate() {
            params.add(
                plane.fd.as_fd(),
                i as u32,
                plane.offset,
                plane.stride,
                modifier_hi,
                modifier_lo,
            );
        }
        // XXX use create
        let buffer = params.create_immed(
            dmabuf.width as i32,
            dmabuf.height as i32,
            dmabuf.format as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.inner.qh,
            (),
        );

        params.destroy();

        buffer
    }
}

pub struct ShmImage<T: AsFd> {
    fd: T,
    pub width: u32,
    pub height: u32,
    pub transform: wl_output::Transform,
}

impl<T: AsFd> ShmImage<T> {
    pub fn image(&self) -> anyhow::Result<image::RgbaImage> {
        let mmap = unsafe { memmap2::Mmap::map(&self.fd.as_fd())? };
        image::RgbaImage::from_raw(self.width, self.height, mmap.to_vec())
            .ok_or_else(|| anyhow::anyhow!("ShmImage had incorrect size"))
    }

    pub fn image_transformed(&self) -> anyhow::Result<image::RgbaImage> {
        let mut image = image::DynamicImage::from(self.image()?);
        image.apply_orientation(wl_transform_to_image_orientation(self.transform));
        match image {
            image::DynamicImage::ImageRgba8(image) => Ok(image),
            _ => unreachable!(),
        }
    }
}

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    sctk::registry_handlers!(OutputState);
}

impl ShmHandler for AppData {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm_state
    }
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let output_info_opt = self.output_state.info(&output);
        self.wayland_helper
            .set_output_info(&output, output_info_opt);

        self.wayland_helper
            .inner
            .outputs
            .lock()
            .unwrap()
            .push(output);
        self.update_output_toplevels();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let output_info_opt = self.output_state.info(&output);
        self.wayland_helper
            .set_output_info(&output, output_info_opt);
        self.update_output_toplevels();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.wayland_helper.set_output_info(&output, None);

        let mut outputs = self.wayland_helper.inner.outputs.lock().unwrap();
        outputs.retain(|x| x != &output);
        self.update_output_toplevels();
    }
}

impl ScreencopyHandler for AppData {
    fn screencopy_state(&mut self) -> &mut ScreencopyState {
        &mut self.screencopy_state
    }

    fn init_done(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session: &CaptureSession,
        formats: &Formats,
    ) {
        if let Some(session) = Session::for_session(session) {
            session.update(|data| {
                data.formats = Some(formats.clone());
            });
        } else if let Some(data) = session.data::<CursorCaptureSessionData>() {
            *data.formats.lock().unwrap() = Some(formats.clone());
            let waker = data.waker.lock().unwrap();
            if let Some(waker) = &*waker {
                waker.wake_by_ref();
            }
        }
    }

    fn stopped(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, session: &CaptureSession) {
        if let Some(session) = Session::for_session(session) {
            session.update(|data| {
                data.stopped = true;
            });
        }
        // TODO signal users of session in some way?
    }

    fn ready(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        screencopy_frame: &CaptureFrame,
        frame: Frame,
    ) {
        if let Some(sender) = screencopy_frame
            .data::<FrameData>()
            .and_then(|data| data.sender.lock().unwrap().take())
        {
            let _ = sender.send(Ok(frame));
        }
    }

    fn failed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        screencopy_frame: &CaptureFrame,
        reason: WEnum<FailureReason>,
    ) {
        if let Some(sender) = screencopy_frame
            .data::<FrameData>()
            .and_then(|data| data.sender.lock().unwrap().take())
        {
            let _ = sender.send(Err(reason));
        }
    }

    fn cursor_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session: &CaptureCursorSession,
    ) {
        let data = session.data::<CursorSessionData>().unwrap();
        if let Some(session) = data.session.upgrade() {
            session.cursor_entered.store(true, Ordering::Relaxed);
        }
    }

    fn cursor_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session: &CaptureCursorSession,
    ) {
        let data = session.data::<CursorSessionData>().unwrap();
        if let Some(session) = data.session.upgrade() {
            session.cursor_entered.store(false, Ordering::Relaxed);
        }
    }

    fn cursor_position(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session: &CaptureCursorSession,
        x: i32,
        y: i32,
    ) {
        let data = session.data::<CursorSessionData>().unwrap();
        if let Some(session) = data.session.upgrade() {
            let mut value = [0; 8];
            value[..4].copy_from_slice(&x.to_ne_bytes());
            value[4..].copy_from_slice(&y.to_ne_bytes());
            let value = u64::from_ne_bytes(value);
            session.cursor_position.store(value, Ordering::Relaxed);
        }
    }

    fn cursor_hotspot(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session: &CaptureCursorSession,
        x: i32,
        y: i32,
    ) {
        let data = session.data::<CursorSessionData>().unwrap();
        if let Some(session) = data.session.upgrade() {
            let mut value = [0; 8];
            value[..4].copy_from_slice(&x.to_ne_bytes());
            value[4..].copy_from_slice(&y.to_ne_bytes());
            let value = u64::from_ne_bytes(value);
            session.cursor_hotspot.store(value, Ordering::Relaxed);
        }
    }
}

impl DmabufHandler for AppData {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_feedback(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _proxy: &ZwpLinuxDmabufFeedbackV1,
        feedback: DmabufFeedback,
    ) {
        // We only create default feedback, so we assume that's what compositor is sending

        let mut dmabuf = self.wayland_helper.inner.dmabuf.lock().unwrap();
        *dmabuf = Some(DmabufHelper {
            feedback: Arc::new(feedback),
            gbm_devices: Default::default(),
        });
    }

    fn created(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _params: &ZwpLinuxBufferParamsV1,
        _buffer: wl_buffer::WlBuffer,
    ) {
    }

    fn failed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _params: &ZwpLinuxBufferParamsV1,
    ) {
    }

    fn released(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _buffer: &wl_buffer::WlBuffer,
    ) {
    }
}

impl SeatHandler for AppData {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: seat::Capability,
    ) {
        if capability == seat::Capability::Pointer {
            let pointer = self.seat_state.get_pointer(qh, &seat).unwrap();
            *self.wayland_helper.inner.pointer.lock().unwrap() = Some((seat, pointer));
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: seat::Capability,
    ) {
        if capability == seat::Capability::Pointer {
            self.wayland_helper
                .inner
                .pointer
                .lock()
                .unwrap()
                .take_if(|(s, _)| *s == seat);
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.wayland_helper
            .inner
            .pointer
            .lock()
            .unwrap()
            .take_if(|(s, _)| *s == seat);
    }
}

impl PointerHandler for AppData {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        _events: &[PointerEvent],
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for AppData {
    fn event(
        _app_data: &mut Self,
        _buffer: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for AppData {
    fn event(
        _app_data: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

struct SessionData {
    session: Weak<SessionInner>,
    session_data: ScreencopySessionData,
}

impl ScreencopySessionDataExt for SessionData {
    fn screencopy_session_data(&self) -> &ScreencopySessionData {
        &self.session_data
    }
}

struct CursorSessionData {
    session: Weak<CursorSessionInner>,
    session_data: ScreencopyCursorSessionData,
}

impl ScreencopyCursorSessionDataExt for CursorSessionData {
    fn screencopy_cursor_session_data(&self) -> &ScreencopyCursorSessionData {
        &self.session_data
    }
}

struct CursorCaptureSessionData {
    session_data: ScreencopySessionData,
    waker: Mutex<Option<std::task::Waker>>,
    formats: Mutex<Option<Formats>>,
}

impl ScreencopySessionDataExt for CursorCaptureSessionData {
    fn screencopy_session_data(&self) -> &ScreencopySessionData {
        &self.session_data
    }
}

struct FrameData {
    frame_data: ScreencopyFrameData,
    #[allow(clippy::type_complexity)]
    sender: Mutex<Option<oneshot::Sender<Result<Frame, WEnum<FailureReason>>>>>,
}

impl ScreencopyFrameDataExt for FrameData {
    fn screencopy_frame_data(&self) -> &ScreencopyFrameData {
        &self.frame_data
    }
}

sctk::delegate_shm!(AppData);
sctk::delegate_registry!(AppData);
sctk::delegate_output!(AppData);
sctk::delegate_dmabuf!(AppData);
sctk::delegate_seat!(AppData);
sctk::delegate_pointer!(AppData);
cosmic_client_toolkit::delegate_screencopy!(AppData);

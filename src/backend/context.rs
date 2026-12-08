// Copyright © 2017-2018 Mozilla Foundation
//
// This program is made available under an ISC-style license.  See the
// accompanying file LICENSE for details.

use crate::backend::*;
use cubeb_backend::{
    ffi, log_enabled, ContextOps, DeviceId, DeviceInfo, DeviceType, Error, InputProcessingParams,
    Ops, Result, Stream, StreamParams, StreamParamsRef,
};
use pulse::{self, ProplistExt};
use pulse_ffi::*;
use std::borrow::Cow;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug)]
pub struct DefaultInfo {
    pub sample_spec: pulse::SampleSpec,
    pub channel_map: pulse::ChannelMap,
}

fn log_cstr(s: *const c_char) -> Cow<'static, str> {
    try_cstr_from(s).map_or(Cow::Borrowed("<null>"), CStr::to_string_lossy)
}

pub const PULSE_OPS: Ops = capi_new!(PulseContext, PulseStream);

/// The `cubeb` handle given to C. cubeb-backend turns every API call into a
/// `&mut PulseContext`, so nothing PulseAudio callbacks or streams can reach
/// lives here: that state is in `ContextShared`, which is only ever accessed
/// through shared references.
#[repr(C)]
#[derive(Debug)]
pub struct PulseContext {
    _ops: *const Ops,
    // Stored behind an `Rc` rather than inline or in a `Box` so that pointers
    // to it, held by PulseAudio and by streams, aren't invalidated when
    // cubeb-backend reborrows this handle mutably. It is never cloned.
    pub(super) shared: Rc<ContextShared>,
    pub(super) context: Option<pulse::Context>,
    devids: Intern,
    // Dropped last: freeing the mainloop in `shared` calls into libpulse.
    #[cfg(feature = "pulse-dlopen")]
    _libpulse: LibLoader,
}

#[derive(Clone, Copy, Debug)]
struct CollectionChanged {
    callback: ffi::cubeb_device_collection_changed_callback,
    user_ptr: *mut c_void,
}

impl Default for CollectionChanged {
    fn default() -> Self {
        CollectionChanged {
            callback: None,
            user_ptr: ptr::null_mut(),
        }
    }
}

/// Context state that PulseAudio callbacks and streams use, on the mainloop
/// thread and on the caller's threads.
#[derive(Debug)]
pub(super) struct ContextShared {
    pub(super) handle: *mut ffi::cubeb,
    pub(super) mainloop: pulse::ThreadedMainloop,
    pub(super) context_name: Option<CString>,
    pub(super) version_0_9_8: bool,
    version_2_0_0: bool,
    error: AtomicBool,
    default_sink_info: Mutex<Option<DefaultInfo>>,
    default_sink_name: Mutex<Option<CString>>,
    default_source_name: Mutex<Option<CString>>,
    input_collection_changed: Mutex<CollectionChanged>,
    output_collection_changed: Mutex<CollectionChanged>,
}

impl ContextShared {
    fn new(handle: *mut ffi::cubeb, context_name: Option<CString>) -> Self {
        let version_str = unsafe { CStr::from_ptr(pulse::library_version()) };
        let version = semver::Version::parse(&version_str.to_string_lossy()).ok();
        let at_least = |v| {
            version.as_ref().is_some_and(|version| {
                *version >= semver::Version::parse(v).expect("Failed to parse version")
            })
        };

        ContextShared {
            handle,
            mainloop: pulse::ThreadedMainloop::new(),
            context_name,
            version_0_9_8: at_least("0.9.8"),
            version_2_0_0: at_least("2.0.0"),
            error: AtomicBool::new(true),
            default_sink_info: Mutex::new(None),
            default_sink_name: Mutex::new(None),
            default_source_name: Mutex::new(None),
            input_collection_changed: Mutex::default(),
            output_collection_changed: Mutex::default(),
        }
    }

    /// Wait, with the mainloop lock held, until `o` completes or `is_good`
    /// reports that the object it runs on has failed.
    pub(super) fn operation_wait(&self, is_good: impl Fn() -> bool, o: &pulse::Operation) -> bool {
        while o.get_state() == PA_OPERATION_RUNNING {
            if !is_good() {
                return false;
            }
            self.mainloop.wait();
        }

        true
    }

    fn notify_collection_changed(&self, which: &Mutex<CollectionChanged>) {
        // Copy out so the callback can re-register without deadlocking.
        let CollectionChanged { callback, user_ptr } = *which.lock().unwrap();
        if let Some(callback) = callback {
            unsafe { callback(self.handle, user_ptr) };
        }
    }

    fn state_from_port(&self, i: *const pa_port_info) -> ffi::cubeb_device_state {
        if !i.is_null() {
            let info = unsafe { *i };
            if self.version_2_0_0 && info.available == PA_PORT_AVAILABLE_NO {
                ffi::CUBEB_DEVICE_STATE_UNPLUGGED
            } else {
                ffi::CUBEB_DEVICE_STATE_ENABLED
            }
        } else {
            ffi::CUBEB_DEVICE_STATE_ENABLED
        }
    }
}

fn server_info_cb(context: &pulse::Context, info: Option<&pulse::ServerInfo>, u: *mut c_void) {
    let ctx = unsafe { &*(u as *const ContextShared) };
    fn sink_info_cb(_: &pulse::Context, i: *const pulse::SinkInfo, eol: i32, u: *mut c_void) {
        let ctx = unsafe { &*(u as *const ContextShared) };
        if eol == 0 {
            let info = unsafe { &*i };
            cubeb_log!(
                "PulseAudio default sink info: name={}, description={}, driver={}, latency={}",
                log_cstr(info.name),
                log_cstr(info.description),
                log_cstr(info.driver),
                info.latency
            );
            *ctx.default_sink_info.lock().unwrap() = Some(DefaultInfo {
                sample_spec: info.sample_spec,
                channel_map: info.channel_map,
            });
        }
        ctx.mainloop.signal();
    }

    // If info is None, then an error occured.
    let Some(info) = info else {
        ctx.mainloop.signal();
        return;
    };

    cubeb_log!(
        "PulseAudio server info: server_name={}, server_version={}, default_sink_name={}, default_source_name={}",
        log_cstr(info.server_name),
        log_cstr(info.server_version),
        log_cstr(info.default_sink_name),
        log_cstr(info.default_source_name)
    );

    // Check if default devices changed, and call the appropriate callback if present.
    let new_sink_name = try_cstr_from(info.default_sink_name).map(|s| s.to_owned());
    let new_source_name = try_cstr_from(info.default_source_name).map(|s| s.to_owned());

    let update = |name: &Mutex<Option<CString>>, new_name: Option<CString>| {
        let mut name = name.lock().unwrap();
        let changed = *name != new_name;
        *name = new_name;
        changed
    };
    let sink_changed = update(&ctx.default_sink_name, new_sink_name);
    let source_changed = update(&ctx.default_source_name, new_source_name);

    if sink_changed {
        ctx.notify_collection_changed(&ctx.output_collection_changed);
    }

    if source_changed {
        ctx.notify_collection_changed(&ctx.input_collection_changed);
    }

    // Fire-and-forget: detach to release our ref without canceling.
    // PulseAudio holds its own ref while the operation is in flight;
    // context_destroy's drain ensures it completes before teardown.
    match context.get_sink_info_by_name(try_cstr_from(info.default_sink_name), sink_info_cb, u) {
        Ok(o) => o.detach(),
        Err(e) => {
            cubeb_log!("Error: get_sink_info_by_name failed: {}", e);
            ctx.mainloop.signal();
        }
    }
}

fn update_collection(
    context: &pulse::Context,
    event: pulse::SubscriptionEvent,
    index: u32,
    u: *mut c_void,
) {
    let ctx = unsafe { &*(u as *const ContextShared) };
    let (f, t) = (event.event_facility(), event.event_type());
    if (f == pulse::SubscriptionEventFacility::Source)
        | (f == pulse::SubscriptionEventFacility::Sink)
    {
        if (t == pulse::SubscriptionEventType::Remove) | (t == pulse::SubscriptionEventType::New) {
            if log_enabled() {
                let op = if t == pulse::SubscriptionEventType::New {
                    "Adding"
                } else {
                    "Removing"
                };
                let dev = if f == pulse::SubscriptionEventFacility::Sink {
                    "sink"
                } else {
                    "source "
                };
                cubeb_log!("{} {} index {}", op, dev, index);
            }

            if f == pulse::SubscriptionEventFacility::Source {
                ctx.notify_collection_changed(&ctx.input_collection_changed);
            }
            if f == pulse::SubscriptionEventFacility::Sink {
                ctx.notify_collection_changed(&ctx.output_collection_changed);
            }
        }
    } else if (f == pulse::SubscriptionEventFacility::Server)
        && (t == pulse::SubscriptionEventType::Change)
    {
        cubeb_log!("Server changed {}", index as i32);
        // Fire-and-forget: detach to release our ref without canceling.
        // context_destroy's drain ensures it completes before teardown.
        match context.get_server_info(server_info_cb, u) {
            Ok(o) => o.detach(),
            Err(e) => {
                cubeb_log!("Error: get_server_info ignored failure: {}", e);
            }
        }
    }
}

impl PulseContext {
    fn _new(name: Option<CString>) -> Result<Box<Self>> {
        #[cfg(feature = "pulse-dlopen")]
        let libpulse = {
            let Some(libpulse) = (unsafe { open() }) else {
                cubeb_log!("libpulse not found");
                return Err(Error::Error);
            };
            if let Some(path) = libpulse.path() {
                cubeb_log!("libpulse loaded from {}", path.to_string_lossy());
            } else {
                cubeb_log!("libpulse loaded from unknown path");
            }
            libpulse
        };

        let mut ctx = Box::<Self>::new_uninit();
        let shared = Rc::new(ContextShared::new(ctx.as_mut_ptr().cast(), name));
        Ok(Box::write(
            ctx,
            PulseContext {
                _ops: &PULSE_OPS,
                shared,
                context: None,
                devids: Intern::new(),
                #[cfg(feature = "pulse-dlopen")]
                _libpulse: libpulse,
            },
        ))
    }

    fn new(name: Option<&CStr>) -> Result<Box<Self>> {
        let mut ctx = PulseContext::_new(name.map(CStr::to_owned))?;

        if ctx.shared.mainloop.start().is_err() {
            cubeb_log!("Error: couldn't start pulse's mainloop");
            return Err(Error::Error);
        }

        if ctx.context_init().is_err() {
            cubeb_log!("Error: couldn't init pulse's context");
            return Err(Error::Error);
        }

        /* server_info_callback performs a second async query,
         * which is responsible for initializing default_sink_info
         * and signalling the mainloop to end the wait. */
        {
            let shared = &*ctx.shared;
            let _mainloop_lock = shared.mainloop.lock_guard();
            if let Some(ref context) = ctx.context {
                // context_destroy drains this operation and the follow-up
                // query before `shared` is dropped.
                let userdata = shared as *const ContextShared as *mut c_void;
                if let Ok(o) = context.get_server_info(server_info_cb, userdata) {
                    shared.operation_wait(|| context.get_state().is_good(), &o);
                }
            }
        }

        /* Update `default_sink_info` when the default device changes. */
        if let Err(e) = ctx.subscribe_notifications(pulse::SubscriptionMask::SERVER) {
            cubeb_log!("subscribe_notifications ignored failure: {}", e);
        }

        // Return the result.
        Ok(ctx)
    }

    fn subscribe_notifications(&self, mask: pulse::SubscriptionMask) -> Result<()> {
        fn success(_: &pulse::Context, success: i32, u: *mut c_void) {
            let mainloop = unsafe { &*(u as *const pulse::ThreadedMainloop) };
            if success != 1 {
                cubeb_log!("subscribe_success ignored failure: {}", success);
            }
            mainloop.signal();
        }

        let shared = &*self.shared;
        if let Some(ref context) = self.context {
            let _mainloop_lock = shared.mainloop.lock_guard();

            // context_destroy clears the subscribe callback before `shared`
            // is dropped, and the subscribe operation is waited for or
            // cancelled before returning.
            context.set_subscribe_callback(update_collection, shared as *const _ as *mut _);

            if let Ok(o) = context.subscribe(mask, success, &shared.mainloop as *const _ as *mut _)
            {
                shared.operation_wait(|| context.get_state().is_good(), &o);
            } else {
                cubeb_log!("Error: context subscribe failed");
                return Err(Error::Error);
            }
        }

        Ok(())
    }
}

impl ContextOps for PulseContext {
    fn init(context_name: Option<&CStr>) -> Result<Box<Self>> {
        PulseContext::new(context_name)
    }

    fn backend_id(&mut self) -> &'static CStr {
        // https://github.com/rust-lang/rust-clippy/issues/13531
        #[allow(clippy::manual_c_str_literals)]
        unsafe {
            CStr::from_ptr(b"pulse-rust\0".as_ptr() as *const _)
        }
    }

    fn max_channel_count(&mut self) -> Result<u32> {
        match *self.shared.default_sink_info.lock().unwrap() {
            Some(ref info) => Ok(u32::from(info.channel_map.channels)),
            None => {
                cubeb_log!("Error: couldn't get the max channel count");
                Err(Error::Error)
            }
        }
    }

    fn min_latency(&mut self, params: StreamParams) -> Result<u32> {
        // According to PulseAudio developers, this is a safe minimum.
        Ok(25 * params.rate() / 1000)
    }

    fn preferred_sample_rate(&mut self) -> Result<u32> {
        match *self.shared.default_sink_info.lock().unwrap() {
            Some(ref info) => Ok(info.sample_spec.rate),
            None => {
                cubeb_log!("Error: Couldn't get the preferred sample rate");
                Err(Error::Error)
            }
        }
    }

    fn supported_input_processing_params(&mut self) -> Result<InputProcessingParams> {
        Ok(InputProcessingParams::NONE)
    }

    fn enumerate_devices(&mut self, devtype: DeviceType) -> Result<Box<[DeviceInfo]>> {
        // SinkInfo and SourceInfo share these fields but no common type.
        macro_rules! pulse_device {
            ($ctx:expr, $info:expr, $device_type:expr) => {{
                let info = $info;
                let proplist = info.proplist();
                PulseDevice {
                    device_type: $device_type,
                    name: unsafe { CStr::from_ptr(info.name) }.to_owned(),
                    description: unsafe { CStr::from_ptr(info.description) }.to_owned(),
                    group_id: proplist.gets("sysfs.path").map(CStr::to_owned),
                    vendor_name: proplist.gets("device.vendor.name").map(CStr::to_owned),
                    state: $ctx.state_from_port(info.active_port),
                    sample_spec: info.sample_spec,
                    max_channels: u32::from(info.channel_map.channels),
                }
            }};
        }

        fn add_output_device(
            _: &pulse::Context,
            i: *const pulse::SinkInfo,
            eol: i32,
            user_data: *mut c_void,
        ) {
            let data = unsafe { &*(user_data as *const PulseDevListData) };
            if eol != 0 {
                data.context.mainloop.signal();
                return;
            }

            debug_assert!(!i.is_null());
            let device = pulse_device!(data.context, unsafe { &*i }, ffi::CUBEB_DEVICE_TYPE_OUTPUT);
            data.list.lock().unwrap().devices.push(device);
        }

        fn add_input_device(
            _: &pulse::Context,
            i: *const pulse::SourceInfo,
            eol: i32,
            user_data: *mut c_void,
        ) {
            let data = unsafe { &*(user_data as *const PulseDevListData) };
            if eol != 0 {
                data.context.mainloop.signal();
                return;
            }

            debug_assert!(!i.is_null());
            let device = pulse_device!(data.context, unsafe { &*i }, ffi::CUBEB_DEVICE_TYPE_INPUT);
            data.list.lock().unwrap().devices.push(device);
        }

        fn default_device_names(
            _: &pulse::Context,
            info: Option<&pulse::ServerInfo>,
            user_data: *mut c_void,
        ) {
            let data = unsafe { &*(user_data as *const PulseDevListData) };
            if let Some(info) = info {
                let mut list = data.list.lock().unwrap();
                list.default_sink_name = super::try_cstr_from(info.default_sink_name)
                    .map(|s| s.to_owned())
                    .unwrap_or_default();
                list.default_source_name = super::try_cstr_from(info.default_source_name)
                    .map(|s| s.to_owned())
                    .unwrap_or_default();
            }

            data.context.mainloop.signal();
        }

        let data = PulseDevListData {
            context: &self.shared,
            list: Mutex::default(),
        };
        let user_data = &data as *const PulseDevListData as *mut c_void;

        if let Some(ref context) = self.context {
            let shared = &*self.shared;
            let _mainloop_lock = shared.mainloop.lock_guard();
            let context_is_good = || context.get_state().is_good();

            // For each operation below, `data` outlives it: either it
            // completes in operation_wait, or dropping it cancels it.
            if let Ok(o) = context.get_server_info(default_device_names, user_data) {
                shared.operation_wait(context_is_good, &o);
            }

            if devtype.contains(DeviceType::OUTPUT) {
                if let Ok(o) = context.get_sink_info_list(add_output_device, user_data) {
                    shared.operation_wait(context_is_good, &o);
                }
            }

            if devtype.contains(DeviceType::INPUT) {
                if let Ok(o) = context.get_source_info_list(add_input_device, user_data) {
                    shared.operation_wait(context_is_good, &o);
                }
            }
        }

        let DevList {
            default_sink_name,
            default_source_name,
            devices,
        } = data.list.into_inner().unwrap();

        let devinfo: Vec<DeviceInfo> = devices
            .into_iter()
            .map(|dev| {
                let default_name = if dev.device_type == ffi::CUBEB_DEVICE_TYPE_OUTPUT {
                    &default_sink_name
                } else {
                    &default_source_name
                };
                let preferred = if dev.name == *default_name {
                    ffi::CUBEB_DEVICE_PREF_ALL
                } else {
                    ffi::CUBEB_DEVICE_PREF_NONE
                };
                let device_id = self.devids.add(&dev.name);
                ffi::cubeb_device_info {
                    device_id,
                    devid: device_id as ffi::cubeb_devid,
                    friendly_name: dev.description.into_raw(),
                    group_id: dev
                        .group_id
                        .map_or(ptr::null(), |s| s.into_raw().cast_const()),
                    vendor_name: dev
                        .vendor_name
                        .map_or(ptr::null(), |s| s.into_raw().cast_const()),
                    device_type: dev.device_type,
                    state: dev.state,
                    preferred,
                    format: ffi::CUBEB_DEVICE_FMT_ALL,
                    default_format: pulse_format_to_cubeb_format(dev.sample_spec.format),
                    max_channels: dev.max_channels,
                    min_rate: 1,
                    max_rate: PA_RATE_MAX,
                    default_rate: dev.sample_spec.rate,
                    latency_lo: 0,
                    latency_hi: 0,
                }
                .into()
            })
            .collect();

        Ok(devinfo.into_boxed_slice())
    }

    fn device_collection_destroy(&mut self, collection: Box<[DeviceInfo]>) -> Result<()> {
        for dev in collection {
            let dev = ffi::cubeb_device_info::from(dev);
            if !dev.group_id.is_null() {
                let _ = unsafe { CString::from_raw(dev.group_id as *mut _) };
            }
            if !dev.vendor_name.is_null() {
                let _ = unsafe { CString::from_raw(dev.vendor_name as *mut _) };
            }
            if !dev.friendly_name.is_null() {
                let _ = unsafe { CString::from_raw(dev.friendly_name as *mut _) };
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_init(
        &mut self,
        stream_name: Option<&CStr>,
        input_device: DeviceId,
        input_stream_params: Option<&StreamParamsRef>,
        output_device: DeviceId,
        output_stream_params: Option<&StreamParamsRef>,
        latency_frames: u32,
        data_callback: ffi::cubeb_data_callback,
        state_callback: ffi::cubeb_state_callback,
        user_ptr: *mut c_void,
    ) -> Result<Stream> {
        if self.shared.error.load(Ordering::Relaxed) {
            self.context_init()?;
        }

        let stm = PulseStream::new(
            self,
            stream_name,
            input_device,
            input_stream_params,
            output_device,
            output_stream_params,
            latency_frames,
            data_callback,
            state_callback,
            user_ptr,
        )?;
        Ok(unsafe { Stream::from_ptr(Box::into_raw(stm) as *mut _) })
    }

    fn register_device_collection_changed(
        &mut self,
        devtype: DeviceType,
        cb: ffi::cubeb_device_collection_changed_callback,
        user_ptr: *mut c_void,
    ) -> Result<()> {
        let shared = &*self.shared;
        let new = CollectionChanged {
            callback: cb,
            user_ptr,
        };
        let old_input = *shared.input_collection_changed.lock().unwrap();
        let old_output = *shared.output_collection_changed.lock().unwrap();

        if devtype.contains(DeviceType::INPUT) {
            *shared.input_collection_changed.lock().unwrap() = new;
        }
        if devtype.contains(DeviceType::OUTPUT) {
            *shared.output_collection_changed.lock().unwrap() = new;
        }

        let mut mask = pulse::SubscriptionMask::empty();
        if shared
            .input_collection_changed
            .lock()
            .unwrap()
            .callback
            .is_some()
        {
            mask |= pulse::SubscriptionMask::SOURCE;
        }
        if shared
            .output_collection_changed
            .lock()
            .unwrap()
            .callback
            .is_some()
        {
            mask |= pulse::SubscriptionMask::SINK;
        }
        /* Default device changed, this is always registered in order to update the
         * `default_sink_info` when the default device changes. */
        mask |= pulse::SubscriptionMask::SERVER;

        if let Err(e) = self.subscribe_notifications(mask) {
            *shared.input_collection_changed.lock().unwrap() = old_input;
            *shared.output_collection_changed.lock().unwrap() = old_output;
            return Err(e);
        }

        Ok(())
    }
}

impl Drop for PulseContext {
    fn drop(&mut self) {
        self.context_destroy();

        let shared = &*self.shared;
        assert!(
            shared
                .input_collection_changed
                .lock()
                .unwrap()
                .callback
                .is_none()
                && shared
                    .output_collection_changed
                    .lock()
                    .unwrap()
                    .callback
                    .is_none()
        );

        if !shared.mainloop.is_null() {
            shared.mainloop.stop();
        }
    }
}

impl PulseContext {
    /* Initialize PulseAudio Context */
    fn context_init(&mut self) -> Result<()> {
        fn error_state(c: &pulse::Context, u: *mut c_void) {
            let ctx = unsafe { &*(u as *const ContextShared) };
            if !c.get_state().is_good() {
                ctx.error.store(true, Ordering::Relaxed);
            }
            ctx.mainloop.signal();
        }

        if self.context.is_some() {
            debug_assert!(self.shared.error.load(Ordering::Relaxed));
            self.context_destroy();
        }

        self.context = pulse::Context::new(
            &self.shared.mainloop.get_api(),
            self.shared.context_name.as_deref(),
        );

        let Some(ref context) = self.context else {
            cubeb_log!("Error: couldn't create pulse's context");
            return Err(Error::Error);
        };

        let ready = {
            let _mainloop_lock = self.shared.mainloop.lock_guard();
            // context_destroy clears the state callback before `shared` is
            // dropped.
            context.set_state_callback(error_state, Rc::as_ptr(&self.shared) as *mut c_void);
            context
                .connect(None, pulse::ContextFlags::empty(), ptr::null())
                .is_ok()
                && self.wait_until_context_ready()
        };

        if !ready {
            self.context_destroy();
            cubeb_log!("Error: error while waiting for pulse's context to be ready");
            return Err(Error::Error);
        }

        self.shared.error.store(false, Ordering::Relaxed);

        Ok(())
    }

    fn context_destroy(&mut self) {
        fn drain_complete(_: &pulse::Context, u: *mut c_void) {
            let mainloop = unsafe { &*(u as *const pulse::ThreadedMainloop) };
            mainloop.signal();
        }

        let shared = &*self.shared;
        let _mainloop_lock = shared.mainloop.lock_guard();
        if let Some(ctx) = self.context.take() {
            // The drain completes in operation_wait, or dropping it cancels
            // it.
            if let Ok(o) = ctx.drain(drain_complete, &shared.mainloop as *const _ as *mut _) {
                shared.operation_wait(|| ctx.get_state().is_good(), &o);
            }
            ctx.clear_state_callback();
            ctx.clear_subscribe_callback();
            ctx.disconnect();
            ctx.unref();
        }
    }

    fn wait_until_context_ready(&self) -> bool {
        if let Some(ref context) = self.context {
            loop {
                let state = context.get_state();
                if !state.is_good() {
                    return false;
                }
                if state == pulse::ContextState::Ready {
                    break;
                }
                self.shared.mainloop.wait();
            }
        }

        true
    }
}

struct PulseDevice {
    device_type: ffi::cubeb_device_type,
    name: CString,
    description: CString,
    group_id: Option<CString>,
    vendor_name: Option<CString>,
    state: ffi::cubeb_device_state,
    sample_spec: pulse::SampleSpec,
    max_channels: u32,
}

#[derive(Default)]
struct DevList {
    default_sink_name: CString,
    default_source_name: CString,
    devices: Vec<PulseDevice>,
}

struct PulseDevListData<'a> {
    context: &'a ContextShared,
    list: Mutex<DevList>,
}

fn pulse_format_to_cubeb_format(format: pa_sample_format_t) -> ffi::cubeb_device_fmt {
    match format {
        PA_SAMPLE_S16LE => ffi::CUBEB_DEVICE_FMT_S16LE,
        PA_SAMPLE_S16BE => ffi::CUBEB_DEVICE_FMT_S16BE,
        PA_SAMPLE_FLOAT32LE => ffi::CUBEB_DEVICE_FMT_F32LE,
        PA_SAMPLE_FLOAT32BE => ffi::CUBEB_DEVICE_FMT_F32BE,
        // Unsupported format, return F32NE
        _ => ffi::CUBEB_DEVICE_FMT_F32NE,
    }
}

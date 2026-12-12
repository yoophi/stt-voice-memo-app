//! Audio-only WinRT recorder. Keep MediaCapture on a dedicated MTA thread.
use recorder_core::*;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, Runtime, plugin::PluginApi};
use windows::{
    Devices::Enumeration::{DeviceAccessInformation, DeviceAccessStatus, DeviceClass},
    Media::{
        Capture::{MediaCapture, MediaCaptureInitializationSettings, StreamingCaptureMode},
        Devices::MediaCapturePauseBehavior,
        MediaProperties::{AudioEncodingQuality, MediaEncodingProfile},
    },
    Storage::StorageFile,
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::{HSTRING, Result as WinResult},
};

struct Active {
    id: RecordingSessionId,
    artifact: ArtifactId,
    path: PathBuf,
    capture: MediaCapture,
    elapsed: Duration,
    since: Option<Instant>,
    rate: u32,
    channels: u16,
}

impl Active {
    fn duration(&self) -> Duration {
        self.elapsed + self.since.map(|t| t.elapsed()).unwrap_or_default()
    }
    fn status(&self) -> RecordingSession {
        let mut session = RecordingSession::recording(self.id.clone());
        if self.since.is_none() {
            session.state = RecordingState::Paused;
        }
        session.duration_ms = self.duration().as_millis() as u64;
        session
    }
    fn begin(path: &std::path::Path) -> WinResult<(MediaCapture, u32, u16)> {
        let settings = MediaCaptureInitializationSettings::new()?;
        settings.SetStreamingCaptureMode(StreamingCaptureMode::Audio)?;
        let capture = MediaCapture::new()?;
        capture.InitializeWithSettingsAsync(&settings)?.get()?;
        let profile = MediaEncodingProfile::CreateM4a(AudioEncodingQuality::High)?;
        let audio = profile.Audio()?;
        let params = (audio.SampleRate()?, audio.ChannelCount()? as u16);
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.get()?;
        capture
            .StartRecordToStorageFileAsync(&profile, &file)?
            .get()?;
        Ok((capture, params.0, params.1))
    }
}

type Task = Box<dyn FnOnce(&mut Option<Active>) + Send>;
pub(crate) struct PlatformRecorder<R: Runtime>(AppHandle<R>, mpsc::Sender<Task>);
fn failure() -> RecorderError {
    RecorderError::new(RecorderErrorCode::RecorderFailure, None, true)
}
fn fail(id: &RecordingSessionId, code: RecorderErrorCode) -> RecorderError {
    RecorderError::new(code, Some(id.clone()), false)
}
fn current<'a>(
    slot: &'a mut Option<Active>,
    id: &RecordingSessionId,
) -> Result<&'a mut Active, RecorderError> {
    slot.as_mut()
        .filter(|a| &a.id == id)
        .ok_or_else(|| fail(id, RecorderErrorCode::StaleSession))
}
pub(crate) fn init<R: Runtime, C: DeserializeOwned>(
    app: &AppHandle<R>,
    _api: PluginApi<R, C>,
) -> crate::error::Result<PlatformRecorder<R>> {
    let (tx, rx) = mpsc::channel::<Task>();
    std::thread::Builder::new()
        .name("audio-capture".into())
        .spawn(move || {
            // SAFETY: this new thread owns the apartment and drops all WinRT objects before uninitializing.
            if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
                return;
            }
            let mut slot = None;
            for task in rx {
                task(&mut slot);
            }
            if let Some(a) = slot {
                let _ = a.capture.Close();
                let _ = fs::remove_file(a.path);
            }
            unsafe {
                RoUninitialize();
            }
        })
        .map_err(|_| failure())?;
    Ok(PlatformRecorder(app.clone(), tx))
}
impl<R: Runtime> PlatformRecorder<R> {
    fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Option<Active>) -> Result<T, RecorderError> + Send + 'static,
    ) -> Result<T, RecorderError> {
        let (tx, rx) = mpsc::channel();
        self.1
            .send(Box::new(move |slot| {
                let _ = tx.send(f(slot));
            }))
            .map_err(|_| failure())?;
        rx.recv().map_err(|_| failure())?
    }
}
impl<R: Runtime> RecorderPort for PlatformRecorder<R> {
    fn permission_status(&mut self) -> Result<PermissionOutcome, RecorderError> {
        self.run(|_| {
            let access = DeviceAccessInformation::CreateFromDeviceClass(DeviceClass::AudioCapture)
                .and_then(|a| a.CurrentStatus())
                .map_err(|_| failure())?;
            Ok(match access {
                DeviceAccessStatus::Allowed => PermissionOutcome::granted(),
                DeviceAccessStatus::Unspecified => PermissionOutcome {
                    state: PermissionState::Undetermined,
                    can_request: true,
                    can_open_settings: false,
                },
                _ => PermissionOutcome {
                    state: PermissionState::Denied,
                    can_request: false,
                    can_open_settings: true,
                },
            })
        })
    }
    fn request_permission(&mut self) -> Result<PermissionOutcome, RecorderError> {
        let status = self.permission_status()?;
        if !status.can_request {
            return Ok(status);
        }
        self.run(|_| {
            let settings = MediaCaptureInitializationSettings::new().map_err(|_| failure())?;
            settings
                .SetStreamingCaptureMode(StreamingCaptureMode::Audio)
                .map_err(|_| failure())?;
            let capture = MediaCapture::new().map_err(|_| failure())?;
            let result = capture
                .InitializeWithSettingsAsync(&settings)
                .and_then(|op| op.get());
            let _ = capture.Close();
            result.map_err(|_| {
                RecorderError::new(RecorderErrorCode::PermissionRequestUnavailable, None, true)
            })?;
            Ok(PermissionOutcome::granted())
        })
    }
    fn status(
        &mut self,
        _: Option<&RecordingSessionId>,
    ) -> Result<RecordingSession, RecorderError> {
        self.run(|slot| {
            Ok(slot
                .as_ref()
                .map_or_else(RecordingSession::idle, Active::status))
        })
    }
    fn start(&mut self, id: &RecordingSessionId) -> Result<RecordingSession, RecorderError> {
        let dir = self
            .0
            .path()
            .app_local_data_dir()
            .map_err(|_| failure())?
            .join("Recordings");
        let id = id.clone();
        self.run(move |slot| {
            if slot.is_some() {
                return Err(fail(&id, RecorderErrorCode::ActiveSessionExists));
            }
            let artifact = ArtifactId::new();
            let path = dir.join(format!("{artifact}.m4a"));
            fs::create_dir_all(dir)
                .and_then(|_| fs::File::create_new(&path))
                .map_err(|_| fail(&id, RecorderErrorCode::StorageUnavailable))?;
            let (capture, rate, channels) = Active::begin(&path).map_err(|e| {
                let _ = fs::remove_file(&path);
                fail(
                    &id,
                    if e.code().0 as u32 == 0x80070005 {
                        RecorderErrorCode::PermissionDenied
                    } else {
                        RecorderErrorCode::AudioSessionFailure
                    },
                )
            })?;
            let a = slot.insert(Active {
                id,
                artifact,
                path,
                capture,
                elapsed: Duration::ZERO,
                since: Some(Instant::now()),
                rate,
                channels,
            });
            Ok(a.status())
        })
    }
    fn pause(&mut self, id: &RecordingSessionId) -> Result<RecordingSession, RecorderError> {
        let id = id.clone();
        self.run(move |slot| {
            let a = current(slot, &id)?;
            a.capture
                .PauseRecordAsync(MediaCapturePauseBehavior::RetainHardwareResources)
                .and_then(|op| op.get())
                .map_err(|_| failure())?;
            a.elapsed = a.duration();
            a.since = None;
            Ok(a.status())
        })
    }
    fn resume(&mut self, id: &RecordingSessionId) -> Result<RecordingSession, RecorderError> {
        let id = id.clone();
        self.run(move |slot| {
            let a = current(slot, &id)?;
            a.capture
                .ResumeRecordAsync()
                .and_then(|op| op.get())
                .map_err(|_| failure())?;
            a.since = Some(Instant::now());
            Ok(a.status())
        })
    }
    fn stop(
        &mut self,
        id: &RecordingSessionId,
        reason: FinalizationReason,
    ) -> Result<FinalizedRecording, RecorderError> {
        let id = id.clone();
        self.run(move |slot| {
            current(slot, &id)?;
            let a = slot.take().ok_or_else(failure)?;
            let duration = a.duration().as_millis() as u64;
            let result = a.capture.StopRecordAsync().and_then(|op| op.get());
            let _ = a.capture.Close();
            result.map_err(|_| fail(&id, RecorderErrorCode::FinalizationFailure))?;
            let mut hash = Sha256::new();
            let bytes = fs::File::open(&a.path)
                .and_then(|mut file| std::io::copy(&mut file, &mut hash))
                .map_err(|_| fail(&id, RecorderErrorCode::InvalidArtifact))?;
            FinalizedRecording::new(
                a.artifact,
                id,
                "audio/mp4",
                "m4a",
                duration,
                bytes,
                a.rate,
                a.channels,
                format!("{:x}", hash.finalize()),
                reason,
            )
        })
    }
    fn cancel(&mut self, id: &RecordingSessionId) -> Result<CleanupOutcome, RecorderError> {
        let id = id.clone();
        self.run(move |slot| {
            let a = current(slot, &id)?;
            let _ = a.capture.StopRecordAsync().and_then(|op| op.get());
            let _ = a.capture.Close();
            let result = match fs::remove_file(&a.path) {
                Ok(()) => CleanupOutcome::Removed,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => CleanupOutcome::NotFound,
                Err(_) => return Err(fail(&id, RecorderErrorCode::CleanupFailure)),
            };
            *slot = None;
            Ok(result)
        })
    }
}

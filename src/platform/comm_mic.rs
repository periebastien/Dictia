//! Micro ouvert « comme un logiciel d'appel » (catégorie Communications de
//! WASAPI) : Windows applique alors son traitement d'appel (suppression de
//! l'écho des haut-parleurs, Focus vocal / Voice Clarity) avant que Dictia
//! ne reçoive le son. Sert au mode Réunion sans casque.

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, AudioCategory_Communications, AudioClientProperties, IAudioCaptureClient,
    IAudioClient2, IAudioSessionControl, IAudioSessionControl2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDCLNT_STREAMOPTIONS_NONE, DEVICE_STATE_ACTIVE,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// `PKEY_Device_FriendlyName` (nom affiché du périphérique, comme cpal).
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Tampon demandé à Windows (en unités de 100 ns) : 200 ms.
const BUFFER_100NS: i64 = 2_000_000;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Micro en mode appel, mono `f32` à la fréquence demandée (Windows
/// convertit lui-même).
pub struct CommMic {
    client: IAudioClient2,
    capture: IAudioCaptureClient,
    event: HANDLE,
    /// Nom du micro ouvert.
    pub name: String,
}

// Les interfaces sont créées en mode multithread (MTA).
unsafe impl Send for CommMic {}

impl CommMic {
    /// Ouvre le micro `name` (nom exact, ou vide pour celui de Windows).
    pub fn open(name: &str, rate: u32) -> Result<Self> {
        // SAFETY : appels COM/WASAPI documentés, paramètres valides ; les
        // objets créés sont gardés dans `Self` et libérés au drop.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("liste des micros")?;
            let device = find(&devices, name)?;
            let label = friendly_name(&device).unwrap_or_default();
            let client: IAudioClient2 = device
                .Activate(CLSCTX_ALL, None)
                .context("activation du micro")?;
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: AudioCategory_Communications,
                Options: AUDCLNT_STREAMOPTIONS_NONE,
            };
            client
                .SetClientProperties(&props)
                .context("mode appel refusé")?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 1,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 4,
                nBlockAlign: 4,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_100NS,
                    0,
                    &format,
                    None,
                )
                .context("initialisation du micro")?;
            let event = CreateEventW(None, false, false, None).context("événement audio")?;
            let mic = Self {
                capture: client.GetService().context("service de capture")?,
                client,
                event,
                name: label,
            };
            mic.client.SetEventHandle(mic.event)?;
            // Ne pas baisser le son des autres applications à cause de nous.
            if let Ok(session) = mic.client.GetService::<IAudioSessionControl>() {
                if let Ok(session) = session.cast::<IAudioSessionControl2>() {
                    let _ = session.SetDuckingPreference(true);
                }
            }
            mic.client.Start().context("démarrage du micro")?;
            Ok(mic)
        }
    }

    /// Attend au plus `timeout` puis ajoute à `out` tout le son disponible.
    pub fn read(&mut self, timeout: Duration, out: &mut Vec<f32>) -> Result<()> {
        // SAFETY : le tampon rendu par GetBuffer contient `frames` échantillons
        // f32 mono (format demandé à l'initialisation) jusqu'à ReleaseBuffer.
        unsafe {
            let wait = WaitForSingleObject(self.event, timeout.as_millis() as u32);
            if wait != WAIT_OBJECT_0 {
                return Ok(());
            }
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize;
                if data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    out.resize(out.len() + n, 0.0);
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(data as *const f32, n));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
            Ok(())
        }
    }
}

impl Drop for CommMic {
    fn drop(&mut self) {
        // SAFETY : arrêt du flux et fermeture de l'événement créé dans `open`.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

unsafe fn find(devices: &IMMDeviceEnumerator, name: &str) -> Result<IMMDevice> {
    if !name.is_empty() {
        let list = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        for i in 0..list.GetCount()? {
            let device = list.Item(i)?;
            if friendly_name(&device).as_deref() == Some(name) {
                return Ok(device);
            }
        }
        log::warn!("micro « {name} » introuvable : micro de Windows utilisé");
    }
    devices
        .GetDefaultAudioEndpoint(eCapture, eConsole)
        .map_err(|e| anyhow!("aucun micro par défaut : {e}"))
}

unsafe fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let value = store.GetValue(&FRIENDLY_NAME).ok()?;
    let text = PropVariantToStringAlloc(&value).ok()?;
    let name = text.to_string().ok();
    CoTaskMemFree(Some(text.0 as *const _));
    name
}

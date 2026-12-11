//! Capture en continu du mode Réunion : mon micro, ou le son du PC (sortie
//! audio de Windows en boucle, WASAPI « loopback » via cpal).

use std::sync::{mpsc, Arc};
use std::thread;

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use tokio::sync::mpsc::UnboundedSender;

use crate::audio::capture::{find_device, is_fatal};
use crate::audio::resample::{downmix, StreamResampler};

/// Source à capturer.
#[derive(Debug, Clone)]
pub enum Input {
    /// Micro (nom exact, ou vide pour celui de Windows).
    Mic(String),
    /// Son joué par le PC (haut-parleurs ou casque par défaut).
    System,
}

type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Capture ouverte ; la fermer (drop) ferme aussi le canal audio.
pub struct Capture {
    stop_tx: mpsc::Sender<()>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
    }
}

impl Capture {
    /// Ouvre `input` ; `tx` reçoit l'audio mono à `rate` Hz par blocs de
    /// 50 ms. Attend l'ouverture effective (erreur si impossible).
    pub fn open(
        input: Input,
        rate: u32,
        tx: UnboundedSender<Vec<f32>>,
        on_error: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let on_error: ErrorCallback = Arc::new(on_error);
        thread::Builder::new()
            .name("dictia-reunion-audio".into())
            .spawn(move || {
                if let Input::Mic(name) = &input {
                    match crate::platform::CommMic::open(name, rate) {
                        Ok(mic) => {
                            log::info!(
                                "réunion : micro « {} » en mode appel (écho retiré par Windows)",
                                mic.name
                            );
                            let _ = ready_tx.send(Ok(()));
                            run_comm_mic(mic, rate, &tx, &stop_rx, &*on_error);
                            return;
                        }
                        Err(e) => log::warn!("réunion : mode appel indisponible ({e:#})"),
                    }
                }
                match open_stream(&input, rate, tx, on_error) {
                    Ok(_stream) => {
                        let _ = ready_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .context("création du thread audio")?;
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| anyhow!("ouverture audio trop lente"))??;
        Ok(Self { stop_tx })
    }
}

/// Lit le micro en mode appel jusqu'à la fermeture, par blocs de 50 ms.
fn run_comm_mic(
    mut mic: crate::platform::CommMic,
    rate: u32,
    tx: &UnboundedSender<Vec<f32>>,
    stop_rx: &mpsc::Receiver<()>,
    on_error: &(dyn Fn(String) + Send + Sync),
) {
    let chunk = (rate / 20) as usize;
    let mut pending: Vec<f32> = Vec::with_capacity(chunk * 2);
    loop {
        match stop_rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            _ => return,
        }
        if let Err(e) = mic.read(std::time::Duration::from_millis(100), &mut pending) {
            on_error(format!("{e:#}"));
            return;
        }
        if pending.len() >= chunk && tx.send(std::mem::take(&mut pending)).is_err() {
            return;
        }
    }
}

fn open_stream(
    input: &Input,
    rate: u32,
    tx: UnboundedSender<Vec<f32>>,
    on_error: ErrorCallback,
) -> Result<Stream> {
    let host = cpal::default_host();
    let (device, supported) = match input {
        Input::Mic(name) => {
            let device = find_device(&host, name)?;
            let config = device
                .default_input_config()
                .context("configuration du micro illisible")?;
            (device, config)
        }
        Input::System => {
            let device = host
                .default_output_device()
                .context("aucune sortie audio par défaut")?;
            let config = device
                .default_output_config()
                .context("configuration de la sortie audio illisible")?;
            (device, config)
        }
    };
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    if let Ok(desc) = device.description() {
        log::info!(
            "réunion : {} « {} » ({} Hz, {} canal(aux), {format:?})",
            match input {
                Input::Mic(_) => "micro",
                Input::System => "son du PC",
            },
            desc.name(),
            config.sample_rate,
            config.channels
        );
    }
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, rate, tx, on_error),
        SampleFormat::I16 => build::<i16>(&device, config, rate, tx, on_error),
        SampleFormat::U16 => build::<u16>(&device, config, rate, tx, on_error),
        SampleFormat::I32 => build::<i32>(&device, config, rate, tx, on_error),
        SampleFormat::I8 => build::<i8>(&device, config, rate, tx, on_error),
        SampleFormat::U8 => build::<u8>(&device, config, rate, tx, on_error),
        SampleFormat::F64 => build::<f64>(&device, config, rate, tx, on_error),
        other => return Err(anyhow!("format audio non pris en charge : {other:?}")),
    }?;
    stream.play().context("démarrage de la capture")?;
    Ok(stream)
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    rate: u32,
    tx: UnboundedSender<Vec<f32>>,
    on_error: ErrorCallback,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut resampler = StreamResampler::new(config.sample_rate, rate);
    let chunk = (rate / 20) as usize;
    let mut pending: Vec<f32> = Vec::with_capacity(chunk * 2);
    let mut scratch: Vec<f32> = Vec::new();
    let stream = device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|&x| x.to_sample::<f32>()));
                downmix(&scratch, channels, |x| resampler.push(x, &mut pending));
                if pending.len() >= chunk {
                    let _ = tx.send(std::mem::take(&mut pending));
                }
            },
            move |err| {
                if is_fatal(err.kind()) {
                    on_error(format!("{err}"));
                } else {
                    log::warn!("réunion : audio : {err}");
                }
            },
            None,
        )
        .context("ouverture du flux audio")?;
    Ok(stream)
}

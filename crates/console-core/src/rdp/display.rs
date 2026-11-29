//! The RDP Display Control channel.

use anyhow::Result;
use ironrdp::core::{decode, impl_as_any};
use ironrdp::displaycontrol::{
    CHANNEL_NAME,
    pdu::{DisplayControlMonitorLayout, DisplayControlPdu, MonitorLayoutEntry},
};
use ironrdp::dvc::{DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp::pdu::{PduResult, decode_err};
use ironrdp::session::ActiveStage;
use ironrdp::svc::ChannelFlags;

#[derive(Default)]
pub(super) struct DisplayControl {
    max_area: u64,
}

impl_as_any!(DisplayControl);

impl DvcProcessor for DisplayControl {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, _: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // Decode the Display Control header before reading capability fields.
        // IronRDP 0.8's DisplayControlClient reads the fields at byte zero.
        if let DisplayControlPdu::Caps(caps) = decode(payload).map_err(|e| decode_err!(e))? {
            self.max_area = caps.max_monitor_area();
        }
        Ok(Vec::new())
    }
}

pub(super) fn display_limit(stage: &mut ActiveStage) -> Option<(u32, u64)> {
    let channel = stage.get_dvc::<DisplayControl>()?;
    let control = channel.channel_processor_downcast_ref::<DisplayControl>()?;
    let id = channel.channel_id()?;
    (control.max_area >= 200 * 200).then_some((id, control.max_area))
}

pub(super) fn resize_frame(
    stage: &mut ActiveStage,
    channel: u32,
    size: (u16, u16),
) -> Result<Vec<u8>> {
    let monitor = DisplayControlMonitorLayout::new_single_primary_monitor(
        size.0.into(),
        size.1.into(),
        None,
        None,
    )?;
    let messages = encode_dvc_messages(
        channel,
        vec![Box::new(DisplayControlPdu::MonitorLayout(monitor))],
        ChannelFlags::empty(),
    )?;
    stage
        .encode_dvc_messages(messages)
        .map_err(|_| anyhow::anyhow!("invalid RDP resize request"))
}

pub(super) fn resize_dimensions(width: u16, height: u16, max_area: u64) -> Option<(u16, u16)> {
    let limit = max_area.min((crate::viewer::session::PIXEL_LIMIT / 4) as u64);
    let (mut width, mut height) =
        MonitorLayoutEntry::adjust_display_size(width.into(), height.into());
    if u64::from(width) * u64::from(height) > limit {
        let scale = (limit as f64 / (f64::from(width) * f64::from(height))).sqrt();
        (width, height) = MonitorLayoutEntry::adjust_display_size(
            (f64::from(width) * scale) as u32,
            (f64::from(height) * scale) as u32,
        );
    }
    (u64::from(width) * u64::from(height) <= limit).then_some((width as u16, height as u16))
}

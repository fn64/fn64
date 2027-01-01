//! Private regression capture for the linked match replay. The task buffers,
//! projection and VI origins are observations of this revision.

use super::Shell;
use fn64_runtime::ControllerPort;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

const ROM_SHA256: &str = "cbd44033868d3747241f5028206056e64836d744c756b5c39dc7b3a446e8ce5b";
const FIRST_READ: u64 = 1260;
const LAST_READ: u64 = 1330;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn task_geometry(ram: &[u8], descriptor: usize) -> Option<serde_json::Value> {
    if word(ram, descriptor)? != 1 {
        return None;
    }
    let start = (word(ram, descriptor + 48)? & 0x007f_ffff) as usize;
    let size = word(ram, descriptor + 52)? as usize;
    if size > 131072 || size % 8 != 0 {
        return None;
    }
    let commands = ram.get(start..start + size)?;
    let mut vertices = Sha256::new();
    let mut loads = 0;
    for command in commands.chunks_exact(8) {
        let op = word(command, 0)?;
        if op >> 24 == 1 {
            let address = word(command, 4)? as usize;
            let length = ((op >> 12) & 255) as usize * 16;
            if length != 0 {
                if let Some(data) = ram.get(address..address.checked_add(length)?) {
                    vertices.update(op.to_be_bytes());
                    vertices.update(data);
                    loads += 1;
                }
            }
        }
    }
    Some(
        json!({"task":descriptor, "ptr":start, "size":size, "top_level_sha":digest(commands),
                "direct_vtx_loads":loads, "direct_vtx_sha":format!("{:x}", vertices.finalize())}),
    )
}

pub(super) fn run(shell: &mut Shell, directory: &Path) -> io::Result<()> {
    if crate::widescreen::profile_id() != Some(ROM_SHA256) || shell.controller_replay.is_none() {
        return Err(io::Error::other(
            "requires a linked video profile, matching ROM and --controller-replay",
        ));
    }
    fs::create_dir_all(directory)?;
    let mut log = BufWriter::new(File::create_new(directory.join("fields.jsonl"))?);
    let mut previous = None;
    let mut count = 0;
    let requested_scale = shell.video.effective_scale_factor();
    let mut saved_geometry = false;
    let mut last_refusal = None;
    for _ in 0..2_000_000 {
        if fn64_abi::vi_field_interval().is_some() {
            break;
        }
        if !fn64_abi::run_one_step() {
            let next = fn64_abi::next_device_deadline()
                .ok_or_else(|| io::Error::other("guest quiesced before VI setup"))?;
            fn64_abi::advance_virtual_time(next);
        }
    }
    if fn64_abi::vi_field_interval().is_none() {
        return Err(io::Error::other("guest exceeded the pre-VI step limit"));
    }
    for pump in 1..=6500 {
        shell.pump_one_frame();
        let read = shell
            .controller_replay
            .as_ref()
            .expect("validated at entry")
            .reads(ControllerPort::ALL[0]);
        let swaps = fn64_abi::vi_swap_count();
        let _ = fn64_abi::take_presented_source_field();
        let delivery = fn64_abi::take_presented_post_vi_field();
        if read > LAST_READ {
            log.flush()?;
            return if count == 0 {
                Err(io::Error::other("zero clock-window fields captured"))
            } else if requested_scale > 1 && !saved_geometry {
                Err(io::Error::other(format!(
                    "no {requested_scale}x match field, last renderer result {last_refusal:?}"
                )))
            } else {
                Ok(())
            };
        }
        if read < FIRST_READ || previous == Some((read, swaps)) {
            continue;
        }
        let Some(fn64_abi::PresentedPostViFieldDelivery::Ready {
            field,
            retrace_at,
            generation,
        }) = delivery
        else {
            continue;
        };
        let origin = field.presentation().scanout.registers().map(|r| r.origin());
        let Some(origin @ (0x38fbc0 | 0x3c7fc0)) = origin else {
            continue;
        };
        if (field.width(), field.height()) != (640, 237) {
            continue;
        }
        if count == 512 {
            return Err(io::Error::other(
                "field capture exceeded the 512-field limit",
            ));
        }
        let tag = format!("{read}-{swaps}-{pump}");
        let (physical, matrix, geometry, following) =
            shell.rdram.with_bytes(|ram| -> io::Result<_> {
                let physical = ram
                    .get(origin as usize..origin as usize + 480 * 237 * 2)
                    .ok_or_else(|| io::Error::other("VI framebuffer outside RDRAM"))?;
                let matrix: [u32; 16] = core::array::from_fn(|i| {
                    word(ram, 0x5aa40 + i * 4).expect("retail RDRAM holds the projection")
                });
                let geometry = [0x38cdb0, 0x38f6e0].map(|address| task_geometry(ram, address));
                Ok((
                    physical.to_vec(),
                    matrix,
                    geometry,
                    digest(&ram[0x5aa80..0x5ab00]),
                ))
            })?;
        let rgba = field.rgba8();
        if requested_scale > 1 && !saved_geometry {
            let paired;
            let geometry = if field.presentation_geometry()
                == Err(fn64_render::PresentationGeometryUnavailable::Pending)
            {
                let control = shell
                    .video
                    .geometry_control
                    .as_ref()
                    .ok_or_else(|| io::Error::other("missing requested GPU control"))?;
                paired = control.wait_for_field(&field, std::time::Duration::from_secs(5));
                match &paired {
                    Ok(completed) if completed.same_native_field(&field) => {
                        completed.presentation_geometry()
                    }
                    Ok(_) => {
                        return Err(io::Error::other(
                            "GPU receipt belongs to a different VI field",
                        ))
                    }
                    Err(reason) => Err(*reason),
                }
            } else {
                field.presentation_geometry()
            };
            match geometry {
                Ok(image) if image.scale() == requested_scale => {
                    let path = directory.join("geometry.rgba");
                    File::create_new(path)?.write_all(image.rgba8())?;
                    let receipt = json!({
                        "field": tag, "origin": origin, "scale": image.scale(),
                        "width": image.width(), "height": image.height(),
                        "rgba_sha256": digest(image.rgba8())
                    });
                    serde_json::to_writer(
                        File::create_new(directory.join("geometry.json"))?,
                        &receipt,
                    )?;
                    saved_geometry = true;
                }
                Ok(_) => {
                    return Err(io::Error::other(
                        "renderer returned the wrong requested geometry scale",
                    ))
                }
                Err(reason) => last_refusal = Some(reason),
            }
        }
        File::create_new(directory.join(format!("{tag}.rgba")))?.write_all(rgba)?;
        File::create_new(directory.join(format!("{tag}.rgba16le")))?.write_all(&physical)?;
        let aspect = crate::widescreen::field_aspect(Some(origin), retrace_at);
        writeln!(
            log,
            "{}",
            json!({
                "tag":tag, "read":read, "swaps":swaps, "pump":pump, "origin":origin,
                "width":field.width(), "height":field.height(), "generation":generation.get(), "tick":retrace_at.get(),
                "display_aspect":format!("{aspect:?}"), "match_active":crate::widescreen::match_active(),
                "requested_mode": match crate::widescreen::requested_aspect() {
                    crate::video_config::CameraAspect::Original => "4x3",
                    crate::video_config::CameraAspect::Widescreen => "16x9",
                    crate::video_config::CameraAspect::Ultrawide => "21x9",
                },
                "matrix":matrix, "following_128_bytes":following,
                "task_geometry":geometry, "rgba_sha256":digest(rgba), "rgba16le_sha256":digest(&physical)
            })
        )?;
        count += 1;
        previous = Some((read, swaps));
    }
    Err(io::Error::other(
        "controller replay did not finish the clock window in 6500 pumps",
    ))
}

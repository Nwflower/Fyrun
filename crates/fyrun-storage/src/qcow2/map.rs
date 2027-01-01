//! Resolve guest ranges through the same confined backing chain as reads.
use super::*;
use crate::RawImageBackend;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageExtent {
    pub start: u64,
    pub length: u64,
    pub depth: u32,
    pub zero: bool,
    pub data: bool,
    pub present: bool,
}

pub(crate) trait Mapped: BlockBackend {
    fn extent(&self, start: u64, end: u64, depth: u32) -> Result<ImageExtent, VmmError>;
    fn collect_layers(
        &self,
        out: &mut Vec<fyrun_types::DiskLayerBinding>,
    ) -> Result<bool, VmmError>;
}

impl Mapped for RawImageBackend {
    fn extent(&self, start: u64, end: u64, depth: u32) -> Result<ImageExtent, VmmError> {
        let (data, stop) = self.allocation(start, end)?;
        Ok(ImageExtent {
            start,
            length: stop - start,
            depth,
            zero: !data,
            data,
            present: true,
        })
    }
    fn collect_layers(
        &self,
        out: &mut Vec<fyrun_types::DiskLayerBinding>,
    ) -> Result<bool, VmmError> {
        match self.snapshot_binding()? {
            Some(layers) => {
                out.extend(layers);
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

impl Mapped for Qcow2Backend {
    fn extent(&self, start: u64, end: u64, depth: u32) -> Result<ImageExtent, VmmError> {
        let state = self.state.read().map_err(|_| invalid("state poisoned"))?;
        state.check()?;
        let (_, table, _, entry) = self.mapping(&state, start)?;
        let h = &self.header;
        let kind = entry.kind(h, start);
        let limit = if table == 0 {
            let span = h.entries() * h.cluster;
            span - start % span
        } else {
            entry.run(h, start)
        };
        let stop = end.min(start + limit);
        if kind == Kind::Hole
            && let Some(base) = &self.backing
        {
            let base_end = base.caps().capacity_bytes.min(stop);
            if start < base_end {
                return base.extent(start, base_end, depth + 1);
            }
        }
        Ok(ImageExtent {
            start,
            length: stop - start,
            depth,
            zero: kind != Kind::Data,
            data: kind == Kind::Data,
            present: kind != Kind::Hole,
        })
    }
    fn collect_layers(
        &self,
        out: &mut Vec<fyrun_types::DiskLayerBinding>,
    ) -> Result<bool, VmmError> {
        let _state = self.state.read().map_err(|_| invalid("state poisoned"))?;
        out.push(crate::raw::layer_binding(
            &self.image.file,
            self.caps.format,
        )?);
        if let Some(base) = &self.backing {
            return base.collect_layers(out);
        }
        Ok(true)
    }
}

/// Adjacent ranges are merged by guest-visible allocation state, regardless
/// of the physical location or compression of their payloads.
pub fn map_image(path: impl AsRef<Path>) -> Result<Vec<ImageExtent>, VmmError> {
    let path = path.as_ref();
    let disk: Box<dyn Mapped> = match img::detect(path)? {
        DiskFormat::RawSparse => Box::new(RawImageBackend::open_read_only(path, 512)?),
        DiskFormat::Qcow2V3 => Box::new(Qcow2Backend::open_for_maintenance(path, false)?),
    };
    let mut rows: Vec<ImageExtent> = Vec::new();
    let end = disk.caps().capacity_bytes;
    let mut at = 0;
    while at < end {
        let row = disk.extent(at, end, 0)?;
        at += row.length;
        if let Some(last) = rows.last_mut()
            && (last.depth, last.data, last.present, last.zero)
                == (row.depth, row.data, row.present, row.zero)
        {
            last.length += row.length;
        } else {
            if rows.len() >= 1 << 20 {
                return Err(VmmError::Unsupported(
                    "image extent map exceeds one million ranges",
                ));
            }
            rows.push(row);
        }
    }
    Ok(rows)
}

//! Convert schema 1 physical measurements to a rotation- and scale-invariant descriptor.
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::value::RawValue;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    schema_version: u8,
    volume_mm3: f64,
    area_mm2: f64,
    solids: u16,
    moments_mm2: [f64; 3],
    #[serde(deserialize_with = "crate::objects")]
    holes: Vec<Hole>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hole {
    diameter_mm: f64,
    depth_mm: f64,
    offset_mm: f64,
}

pub struct Descriptor {
    pub shape: [f32; 12],
    pub scale: f64,
    pub holes: i32,
}

impl<'de> Deserialize<'de> for Descriptor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        if raw.get().len() > 64 * 1024 {
            return Err(D::Error::custom("fingerprint too large"));
        }
        let fp: Fingerprint = crate::parse_object(raw).map_err(D::Error::custom)?;
        fp.descriptor()
            .ok_or_else(|| D::Error::custom("invalid fingerprint"))
    }
}

fn positive(value: f64, max: f64) -> bool {
    value > 0.0 && value <= max
}

impl Fingerprint {
    fn descriptor(self) -> Option<Descriptor> {
        if self.schema_version != 1
            || !positive(self.volume_mm3, 1e30)
            || !positive(self.area_mm2, 1e20)
            || !(1..=10000).contains(&self.solids)
            || !self.moments_mm2.is_sorted()
            || !self.moments_mm2.iter().all(|&m| positive(m, 1e20))
            || self.holes.len() > 256
        {
            return None;
        }
        let scale = self.volume_mm3.cbrt();
        let count = self.holes.len();
        // Subtract logarithms to avoid overflowing when dividing by a tiny area.
        let relative_area = |x: f64| (x.ln() - 2.0 * scale.ln()) as f32;
        let mut shape = [0.; 12];
        shape[0] = relative_area(self.area_mm2);
        shape[1..4].copy_from_slice(&self.moments_mm2.map(relative_area));
        shape[4] = f32::from(self.solids).ln();
        shape[5] = (count as f32).sqrt();

        // Sort each length distribution independently. The order in which a CAD
        // engine enumerates faces can change when the part rotates.
        let mut lengths = [Vec::new(), Vec::new(), Vec::new()];
        for h in self.holes {
            if !positive(h.diameter_mm, 1e10)
                || !positive(h.depth_mm, 1e10)
                || !(0.0..=1e10).contains(&h.offset_mm)
            {
                return None;
            }
            lengths[0].push(h.diameter_mm);
            lengths[1].push(h.depth_mm);
            lengths[2].push(h.offset_mm);
        }
        if count > 0 {
            for (i, mut values) in lengths.into_iter().enumerate() {
                values.sort_unstable_by(f64::total_cmp);
                let relative = |x: f64| (x / scale).ln_1p();
                let mean = values.iter().map(|&v| relative(v)).sum::<f64>() / count as f64;
                shape[6 + 2 * i] = mean as f32;
                shape[7 + 2 * i] = relative(values[count - 1]) as f32;
            }
        }
        Some(Descriptor {
            shape,
            scale,
            holes: count as i32,
        })
    }
}

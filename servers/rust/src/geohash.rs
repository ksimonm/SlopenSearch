//! Geohashes (base-32, longitude bit first), as Lucene's `Geohash` encodes them.
//! Backed by the `geohash` crate with OpenSearch/Lucene boundary & precision semantics.

pub const CHARS: &[u8] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// The geohash of `precision` characters of the cell holding (lat, lon).
pub fn encode(lat: f64, lon: f64, precision: usize) -> String {
    if precision == 0 {
        return String::new();
    }
    let clamped_lat = lat.clamp(-90.0, 90.0);
    let clamped_lon = lon.clamp(-180.0, 180.0);
    geohash::encode(geohash::Coord { x: clamped_lon, y: clamped_lat }, precision).unwrap_or_default()
}

/// Bounds (lat_lo, lat_hi, lon_lo, lon_hi) of a geohash cell (case-insensitive); the
/// empty hash is the whole world, an invalid character gives `None`.
pub fn bounds(s: &str) -> Option<(f64, f64, f64, f64)> {
    if s.is_empty() {
        return Some((-90.0, 90.0, -180.0, 180.0));
    }
    if !s.bytes().all(|b| CHARS.contains(&b.to_ascii_lowercase())) {
        return None;
    }
    let lower: String = s.chars().take(12).map(|c| c.to_ascii_lowercase()).collect();
    let rect = geohash::decode_bbox(&lower).ok()?;
    Some((rect.min().y, rect.max().y, rect.min().x, rect.max().x))
}

/// The point a geohash stands for where OpenSearch reads a geo point
/// (`GeoPoint#resetFromGeoHash`): the bottom-left corner (lat, lon) of its cell, of at
/// most 12 characters. Empty or invalid hashes give `None`.
pub fn decode(s: &str) -> Option<(f64, f64)> {
    if s.is_empty() {
        return None;
    }
    let cell = s.char_indices().nth(12).map(|(i, _)| &s[..i]).unwrap_or(s);
    let (lat_lo, _, lon_lo, _) = bounds(cell)?;
    bounds(s)?;
    Some((lat_lo, lon_lo))
}

/// Lucene's `Geohash#longEncode`: the hash bits followed by 4 bits of length, as a
/// signed long (12 characters use all 64 bits).
pub fn long_encode(hash: &str) -> i64 {
    let mut l: u64 = 0;
    for c in hash.bytes().take(12) {
        let b = CHARS.iter().position(|x| *x == c).unwrap_or(0) as u64;
        l = (l << 5) | b;
    }
    ((l << 4) | hash.len().min(12) as u64) as i64
}

/// The (up to eight) cells of the same precision around a geohash cell.
pub fn neighbors(gh: &str) -> Vec<String> {
    let Some((a, b, c, d)) = bounds(gh) else { return vec![] };
    let (lat, lon) = ((a + b) / 2.0, (c + d) / 2.0);
    let (dlat, dlon) = (b - a, d - c);
    let mut out = vec![];
    for i in -1i32..=1 {
        for j in -1i32..=1 {
            if i == 0 && j == 0 {
                continue;
            }
            let nlat = lat + i as f64 * dlat;
            if !(-90.0..=90.0).contains(&nlat) {
                continue;
            }
            let mut nlon = lon + j as f64 * dlon;
            if nlon > 180.0 {
                nlon -= 360.0;
            }
            if nlon < -180.0 {
                nlon += 360.0;
            }
            out.push(encode(nlat, nlon, gh.len()));
        }
    }
    out
}

//! When a test takes two shapes for the same. The GeoSPARQL compliance runner uses it too.

use geo::{Geometry, HasDimensions, MapCoords, Relate};

/// Whether the shapes have the same points, to a millionth of a unit: the clipping arithmetic of
/// systems differs. How they are written down doesn't count.
pub(crate) fn same_shape(a: &Geometry<f64>, b: &Geometry<f64>) -> bool {
    let snap = |g: &Geometry<f64>| {
        g.map_coords(|c| geo::coord! { x: (c.x * 1e6).round() / 1e6, y: (c.y * 1e6).round() / 1e6 })
    };
    (a.is_empty() && b.is_empty()) || snap(a).relate(&snap(b)).is_equal_topo()
}

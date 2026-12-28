//! The distance in metres between two shapes whose coordinates are degrees (CRS84): the shortest
//! geodesic between any two of their points (OGC 22-047r1, 10.9.15), on the WGS 84 ellipsoid.
//!
//! A side is straight in degrees, as the relations read it, and longitudes may go on past 180: a
//! shape is where it is after any whole turn. Two shapes that don't meet are nearest at a corner of
//! one of them, but for slanted sides of many degrees, which the flattened globe bends towards each
//! other between their ends. So each corner is held against the other's sides, and each place ten
//! degrees further along a slanted side of more than 30 against the other's slanted ones.
//!
//! Along a parallel the way to a corner grows with the difference in longitude, on every globe that is
//! the same all round: the place nearest in longitude is the nearest. Along a meridian there is one
//! nearest place; about 90 degrees away the flattening decides, and farther it is an end. So the
//! sides of a box take one search each, however wide it is; a slanted side takes one every five
//! degrees.
//!
//! A geodesic costs as much as a dozen looks by a formula that is off by less than [`OFF`]. So the
//! shapes are searched by the formula, and only the places that can still be the nearest are
//! measured ([`Finalists`]). On sides of many degrees a few hundred-thousandths of the
//! distance can be lost, else nothing that a number shows.

use geo::{
    BoundingRect, Coord, CoordsIter, Distance, Geodesic, GeodesicBearing, Geometry, Line,
    LineString, LinesIter, MapCoords, Point, Polygon, Rect, Relate,
};

const RADIUS: f64 = 6_378_137.0;
const FLATTENING: f64 = 1.0 / 298.257_223_563;
const ECCENTRICITY_SQUARED: f64 = FLATTENING * (2.0 - FLATTENING);

/// More than [`Place::about`] is off, as a share of the distance: 1.3e-5 was the most found.
const OFF: f64 = 5e-5;

/// Nowhere is the globe bent more than a sphere of this radius: no geodesic is shorter than the way on it.
const INNER_RADIUS: f64 = RADIUS * (1.0 - ECCENTRICITY_SQUARED);
const INNER_DEGREE: f64 = INNER_RADIUS * std::f64::consts::PI / 180.0;

pub(super) fn metres_between(a: &Geometry<f64>, b: &Geometry<f64>) -> Option<f64> {
    let points = matches!((a, b), (Geometry::Point(_), Geometry::Point(_)));
    if !points && a.relate(b).is_intersects() {
        return Some(0.0);
    }
    if !(on_globe(a) && on_globe(b)) {
        return None;
    }
    if let (Geometry::Point(a), Geometry::Point(b)) = (a, b) {
        return Some(Geodesic.distance(*a, *b));
    }
    // They also meet if they do so after a whole turn that brings their boxes together.
    let (a_box, b_box) = (a.bounding_rect()?, b.bounding_rect()?);
    let first = ((a_box.min().x - b_box.max().x) / 360.0).ceil() as i32;
    let last = ((a_box.max().x - b_box.min().x) / 360.0).floor() as i32;
    for turn in (first..=last).filter(|turn| *turn != 0) {
        let by = 360.0 * f64::from(turn);
        let there = b.map_coords(|c| geo::coord! { x: c.x + by, y: c.y });
        if a.relate(&there).is_intersects() {
            return Some(0.0);
        }
    }
    let metres = search((a, &a_box), (b, &b_box));
    metres.is_finite().then_some(metres)
}

/// Whether each coordinate is a place on the globe, within ten turns of it (so that a side's pieces
/// can be counted).
pub(super) fn on_globe(shape: &Geometry<f64>) -> bool {
    let within = |c: Coord<f64>| c.x.abs() <= 3_600.0 && c.y.abs() <= 90.0;
    shape.coords_iter().all(within)
}

/// How near two shapes are that don't meet, each with its box.
fn search(a: (&Geometry<f64>, &Rect<f64>), b: (&Geometry<f64>, &Rect<f64>)) -> f64 {
    let mut finalists = Finalists::new();
    for ((from, _), (to, to_box)) in [(a, b), (b, a)] {
        // The place looked from last, and what the other shape is away from it at least.
        let mut last: Option<(Coord<f64>, f64)> = None;
        let mut hold = |at, slanted_only: bool| {
            // From here it is nearer than that by no more than the way between the two.
            let bound = finalists.bound();
            if last.is_some_and(|(there, away)| away - at_most(at - there) >= bound) {
                return;
            }
            let mut corner = Corner::new(at, bound);
            let away = corner.box_away(to_box);
            if away >= bound {
                last = Some((at, away));
                return;
            }
            // The side that looks nearest goes first: most others then lie out of reach.
            let mut first = (f64::INFINITY, None);
            if bound.is_infinite() {
                each_side(to, &mut |side| {
                    let (_, square) = foot(side.start - at, side.end - at, corner.scale);
                    if square < first.0 {
                        first = (square, Some(side));
                    }
                });
                if let Some(side) = first.1 {
                    corner.side(side, &mut finalists);
                }
            }
            each_side(to, &mut |side| {
                if first.1 != Some(side) && (slanted(side) || !slanted_only) {
                    corner.side(side, &mut finalists);
                }
            });
            if !slanted_only {
                last = Some((at, corner.away));
            }
        };
        each_corner(from, &mut |at| hold(at, false));
        each_side(from, &mut |side| {
            let long = degrees(side.start, side.end);
            if long > 30.0 && slanted(side) {
                let n = (long / 10.0).ceil() as i32;
                let at = |i| along(side.start, side.end, f64::from(i) / f64::from(n));
                (1..n).for_each(|i| hold(at(i), true));
            }
        });
    }
    finalists.measure();
    finalists.metres
}

/// A place that can be the nearest to a corner: that share of the way from `a` to `b`, what the formula
/// says, and whether the way to the corner leads clearly off the piece there.
struct Finalist {
    corner: Place,
    a: Coord<f64>,
    b: Coord<f64>,
    share: f64,
    about: f64,
    off: bool,
}

/// How near the shapes are as far as is known, by the formula and measured, and what waits to be
/// measured.
struct Finalists {
    about: f64,
    metres: f64,
    /// Of the two places measured nearest, what makes their distance ([`Place::apart`]).
    nearest: Option<[f64; 3]>,
    held: Vec<Finalist>,
}

impl Finalists {
    const ROOM: usize = 8;

    fn new() -> Self {
        Finalists {
            about: f64::INFINITY,
            metres: f64::INFINITY,
            nearest: None,
            held: Vec::with_capacity(Self::ROOM),
        }
    }

    /// What is no nearer than this can't be the nearest.
    fn bound(&self) -> f64 {
        (self.about * (1.0 + 4.0 * OFF)).min(self.metres * (1.0 + 2.0 * OFF))
    }

    fn take(&mut self, finalist: Finalist) {
        self.about = self.about.min(finalist.about);
        if self.held.len() == Self::ROOM {
            self.measure();
        }
        self.held.push(finalist);
    }

    fn measure(&mut self) {
        for Finalist {
            corner,
            a,
            b,
            share,
            about,
            off,
        } in self.held.drain(..)
        {
            let there = along(a, b, share);
            let apart = Some(corner.apart(there));
            // Not what can't be the nearest any more, nor the nearest pair again or its mirror image. A
            // place on a side but for rounding is 0 away by the formula, and is measured.
            if about * (1.0 - OFF) > self.metres.min(self.about * (1.0 + 2.0 * OFF))
                || (off && self.nearest == apart)
            {
                continue;
            }
            let metres = if off {
                Geodesic.distance(Point(corner.at), Point(corner.plus(there)))
            } else {
                corner.walk(a, b, share, 1e-10, Place::geodesic).0
            };
            if metres < self.metres {
                (self.metres, self.nearest) = (metres, apart);
            }
        }
    }
}

/// Every side of the shape; a point is a side without length.
fn each_side(shape: &Geometry<f64>, each: &mut dyn FnMut(Line<f64>)) {
    match shape {
        Geometry::Point(p) => each(Line::new(p.0, p.0)),
        Geometry::MultiPoint(m) => m.iter().for_each(|p| each(Line::new(p.0, p.0))),
        Geometry::Line(l) => each(*l),
        Geometry::LineString(l) => l.lines().for_each(each),
        Geometry::MultiLineString(m) => m.lines_iter().for_each(each),
        Geometry::Polygon(p) => p.lines_iter().for_each(each),
        Geometry::MultiPolygon(m) => m.lines_iter().for_each(each),
        Geometry::Rect(r) => r.lines_iter().for_each(each),
        Geometry::Triangle(t) => t.lines_iter().for_each(each),
        Geometry::GeometryCollection(c) => c.iter().for_each(|g| each_side(g, each)),
    }
}

/// Every corner of the shape, that which closes a ring once.
fn each_corner(shape: &Geometry<f64>, each: &mut dyn FnMut(Coord<f64>)) {
    let mut line = |l: &LineString<f64>| {
        let closing = usize::from(l.0.len() > 1 && l.is_closed());
        l.0[closing..].iter().for_each(|c| each(*c));
    };
    match shape {
        Geometry::LineString(l) => line(l),
        Geometry::MultiLineString(m) => m.iter().for_each(line),
        Geometry::Polygon(p) => rings(p).for_each(line),
        Geometry::MultiPolygon(m) => m.iter().flat_map(rings).for_each(line),
        Geometry::GeometryCollection(c) => c.iter().for_each(|g| each_corner(g, each)),
        _ => shape.coords_iter().for_each(each),
    }
}

fn rings(polygon: &Polygon<f64>) -> impl Iterator<Item = &LineString<f64>> {
    std::iter::once(polygon.exterior()).chain(polygon.interiors())
}

/// Whether the side runs neither along a parallel nor along a meridian.
fn slanted(side: Line<f64>) -> bool {
    side.start.x != side.end.x && side.start.y != side.end.y
}

/// How many degrees it is from one to the other, along or up.
fn degrees(a: Coord<f64>, b: Coord<f64>) -> f64 {
    (b.x - a.x).abs().max((b.y - a.y).abs())
}

/// The place that share of the way from `a` to `b`: at the end `b` itself, as the next side has it.
fn along(a: Coord<f64>, b: Coord<f64>, share: f64) -> Coord<f64> {
    if share == 1.0 { b } else { a + (b - a) * share }
}

/// No way so many degrees along and up is longer than this, in metres: a degree of longitude is longest
/// at the equator, one of latitude at a pole.
fn at_most(degrees: Coord<f64>) -> f64 {
    degrees.x.abs() * 111_320.0 + degrees.y.abs() * 111_695.0
}

/// Metres to a degree of longitude and to one of latitude, at the latitude of this sine and cosine.
fn per_degree((sin, cos): (f64, f64)) -> [f64; 2] {
    let w = 1.0 - ECCENTRICITY_SQUARED * sin * sin;
    [
        (RADIUS * cos / w.sqrt()).to_radians(),
        (RADIUS * (1.0 - ECCENTRICITY_SQUARED) / (w * w.sqrt())).to_radians(),
    ]
}

/// Where the line from `a` to `b` is nearest to the origin, from 0 to 1, and the square of that
/// distance, in a plane with these scales.
fn foot(a: Coord<f64>, b: Coord<f64>, [x, y]: [f64; 2]) -> (f64, f64) {
    let (a, d) = ([a.x * x, a.y * y], [(b.x - a.x) * x, (b.y - a.y) * y]);
    let long = d[0] * d[0] + d[1] * d[1];
    let t = if long > 0.0 {
        (-(a[0] * d[0] + a[1] * d[1]) / long).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let [u, v] = [a[0] + t * d[0], a[1] + t * d[1]];
    (t, u * u + v * v)
}

/// What a look from a place at a corner tells: the metres, and the way there as east and north, one
/// long together.
type Look = (f64, [f64; 2]);

/// A corner, with the sine and cosine of its latitude. Places on the other shape are given from it on.
#[derive(Clone, Copy)]
struct Place {
    at: Coord<f64>,
    trig: (f64, f64),
    /// What is no nearer than this needs no exact look.
    least: f64,
}

impl Place {
    /// The look by the formula of Andoyer and Lambert, the way on a sphere corrected to the first order
    /// in the flattening. It fails for places nearly opposite: past 15,000 km it is the geodesic, or the
    /// way on the inner sphere where that alone is no nearer than `least`.
    fn about(&self, there: Coord<f64>, (sin, cos): (f64, f64)) -> Look {
        let (corner_sin, corner_cos) = self.trig;
        let (turn_sin, turn_cos) = (-there.x).to_radians().sin_cos();
        let east = corner_cos * turn_sin;
        let north = cos * corner_sin - sin * corner_cos * turn_cos;
        let across = (east * east + north * north).sqrt();
        let ahead = sin * corner_sin + cos * corner_cos * turn_cos;
        let way = across.atan2(ahead);
        if way > 2.35 {
            let inner = INNER_RADIUS * way;
            if inner * (1.0 - OFF) < self.least {
                return self.geodesic(there, (sin, cos));
            }
            return (inner, [east / across, north / across]);
        }
        if across == 0.0 {
            return (0.0, [0.0; 2]);
        }
        let ratio = across / way;
        let sum = (3.0 * ratio - 1.0) / (1.0 + ahead) * ((sin + corner_sin) / 2.0).powi(2);
        let difference = (3.0 * ratio + 1.0) * (1.0 + ahead) / (across * across)
            * ((sin - corner_sin) / 2.0).powi(2);
        // Below a nanometre `difference` is rounding, and can take it below 0.
        let metres = (RADIUS * way * (1.0 + FLATTENING * (sum - difference))).max(0.0);
        (metres, [east / across, north / across])
    }

    /// The look by the geodesic.
    fn geodesic(&self, there: Coord<f64>, _: (f64, f64)) -> Look {
        let place = Point(self.plus(there));
        let (bearing, metres) = place.geodesic_bearing_distance(Point(self.at));
        let (east, north) = bearing.to_radians().sin_cos();
        (metres, [east, north])
    }

    /// From that share of the piece on along it, until a look says that no more than so small a share of
    /// the distance is still to be gained. Tells the metres and the share of the nearest place looked
    /// from, and the cosine between the piece and the way to the corner.
    fn walk(
        &self,
        a: Coord<f64>,
        b: Coord<f64>,
        mut t: f64,
        fine: f64,
        look: fn(&Self, Coord<f64>, (f64, f64)) -> Look,
    ) -> (f64, f64, f64) {
        let (mut nearest, mut last) = ((f64::INFINITY, t, 0.0), None::<[f64; 2]>);
        for _ in 0..8 {
            let there = along(a, b, t);
            let trig = self.latitude(there);
            let (metres, [east, north]) = look(self, there, trig);
            let [x, y] = per_degree(trig);
            let [x, y] = [(b.x - a.x) * x, (b.y - a.y) * y];
            let long = (x * x + y * y).sqrt();
            let slope = east * x + north * y;
            if metres < nearest.0 {
                nearest = (metres, t, slope / long);
            }
            // How fast the distance shrinks along the piece, and how fast that changes: as in a plane,
            // less the farther it is and not at all from a quarter of the globe on; then as the last
            // two places tell it.
            let plane = (1.0 - (metres / 1e7).powi(2)).max(1e-3);
            let bend = last
                .map(|[before, was]| (was - slope) / (t - before))
                .filter(|bend| *bend > 0.0)
                .unwrap_or(plane * long * long / metres);
            let next = (t + slope / bend).clamp(0.0, 1.0);
            let gains = ((next - t) * slope).abs() > fine * metres;
            if !gains {
                break;
            }
            (last, t) = (Some([t, slope]), next);
        }
        nearest
    }

    /// What makes the distance to that place, on a globe that is the same all round: the two latitudes,
    /// whichever is whose, and the difference in longitude, which is none at a pole.
    fn apart(&self, there: Coord<f64>) -> [f64; 3] {
        let (a, b) = (self.at.y, self.plus(there).y);
        let pole = a.abs() == 90.0 || b.abs() == 90.0;
        [a.min(b), a.max(b), if pole { 0.0 } else { there.x.abs() }]
    }

    /// Where that is on the globe. The sum can round to past a pole.
    fn plus(&self, there: Coord<f64>) -> Coord<f64> {
        geo::coord! { x: self.at.x + there.x, y: (self.at.y + there.y).clamp(-90.0, 90.0) }
    }

    /// The sine and cosine of its latitude.
    fn latitude(&self, there: Coord<f64>) -> (f64, f64) {
        self.plus(there).y.to_radians().sin_cos()
    }
}

/// How near the other shape is to a corner, as far as is known.
struct Corner {
    place: Place,
    /// Metres to a degree here.
    scale: [f64; 2],
    /// The place looked at last, and what it is away at least.
    last: Option<(Coord<f64>, f64)>,
    /// What the other shape is away at least, by the sides taken in so far.
    away: f64,
}

impl Corner {
    fn new(at: Coord<f64>, least: f64) -> Self {
        let trig = at.y.to_radians().sin_cos();
        Corner {
            place: Place { at, trig, least },
            scale: per_degree(trig),
            last: None,
            away: f64::INFINITY,
        }
    }

    /// What every place between the two is away at least.
    fn at_least(&self, a: Coord<f64>, b: Coord<f64>) -> f64 {
        let (_, square) = foot(a, b, [self.across(a.y, b.y), 1.0]);
        let farthest = a.x.abs().max(b.x.abs()).max(a.y.abs()).max(b.y.abs());
        on_inner_sphere(square, farthest)
    }

    /// What every place in the box is away at least, whichever way round the globe.
    fn box_away(&self, there: &Rect<f64>) -> f64 {
        let (low, high) = (there.min() - self.place.at, there.max() - self.place.at);
        let west = low.x.rem_euclid(360.0);
        let along = west.min(360.0 - west - there.width()).max(0.0);
        let up = low.y.max(-high.y).max(0.0);
        let square = (along * self.across(low.y, high.y)).powi(2) + up * up;
        on_inner_sphere(square, along.max(up))
    }

    /// In the haversine formula, hav(way) = hav(up) + cos cos hav(along), the root of the two cosines, the
    /// second the least of the latitudes between these two: that is at one of them.
    fn across(&self, south: f64, north: f64) -> f64 {
        let (sin, cos) = self.place.trig;
        // No more than the cosine there, as cos(x) is at least 1 - x² / 2, and sin(x) between x - x³ / 6
        // and x.
        let cosine = |up: f64| {
            let up = up.to_radians();
            let turned = -sin * up;
            cos * (1.0 - up * up / 2.0) + turned.min(turned * (1.0 - up * up / 6.0))
        };
        (cos * cosine(south).min(cosine(north)).max(0.0)).sqrt()
    }

    /// Whether every place between the two is at least `least` away.
    fn beyond(&mut self, a: Coord<f64>, b: Coord<f64>) -> bool {
        let near_last = |(there, away)| away - farther_end(a, b, there);
        let away = self.at_least(a, b).max(self.last.map_or(0.0, near_last));
        let beyond = away >= self.place.least;
        if beyond {
            self.away = self.away.min(away);
        }
        beyond
    }

    /// Takes the side in, each way round the globe on which it comes within 180 degrees.
    fn side(&mut self, side: Line<f64>, finalists: &mut Finalists) {
        let (a, b) = (side.start - self.place.at, side.end - self.place.at);
        // Well beyond by the latitude alone; if only just, the whole bound tells how far it is.
        let up = a.y.min(b.y).max(-a.y.max(b.y)) * INNER_DEGREE;
        if up >= 1.5 * self.place.least {
            self.away = self.away.min(up);
            return;
        }
        let (west, east) = (a.x.min(b.x), a.x.max(b.x));
        if west >= -180.0 && east <= 180.0 {
            return self.stretch(a, b, finalists);
        }
        let first = ((-180.0 - east) / 360.0).ceil() as i32;
        let last = ((180.0 - west) / 360.0).floor() as i32;
        for turn in first..=last {
            let turn = geo::coord! { x: 360.0 * f64::from(turn), y: 0.0 };
            self.stretch(a + turn, b + turn, finalists);
        }
    }

    fn stretch(&mut self, a: Coord<f64>, b: Coord<f64>, finalists: &mut Finalists) {
        if self.beyond(a, b) {
            return;
        }
        let long = degrees(a, b);
        // Along a meridian about 90 degrees away the distance hardly changes, and the flattening decides.
        let flat = a.x == b.x && (a.x.abs() - 90.0).abs() <= 2.0;
        if long <= 5.0 || !(flat || slanted(Line::new(a, b))) {
            return self.piece(a, b, finalists);
        }
        // From far away a longer piece can have more than one nearest place.
        let pieces = (long / 5.0).ceil();
        for n in 0..pieces as i32 {
            let [a, b] = [n, n + 1].map(|n| along(a, b, f64::from(n) / pieces));
            if !self.beyond(a, b) {
                self.piece(a, b, finalists);
            }
        }
    }

    fn piece(&mut self, a: Coord<f64>, b: Coord<f64>, finalists: &mut Finalists) {
        let parallel = a.y == b.y;
        let (t, _) = foot(a, b, if parallel { [1.0, 0.0] } else { self.scale });
        let look = |there| self.place.about(there, self.place.latitude(there)).0;
        let (mut about, mut share, mut slope) = if parallel {
            (look(along(a, b, t)), t, 0.0)
        } else {
            self.place.walk(a, b, t, 1e-6, Place::about)
        };
        if about > 1e7 && !parallel {
            // From a quarter of the globe on it can be least at an end that the walk leads away from.
            for (end, there, out) in [(0.0, a, -1.0), (1.0, b, 1.0)] {
                let metres = if share == end { about } else { look(there) };
                if metres < about {
                    (about, share, slope) = (metres, end, out);
                }
            }
        }
        let away = about * (1.0 - OFF);
        self.last = Some((along(a, b, share), away));
        self.away = self.away.min(away);
        if away >= self.place.least {
            return;
        }
        let off = parallel || (share == 0.0 && slope < -0.02) || (share == 1.0 && slope > 0.02);
        let corner = self.place;
        finalists.take(Finalist {
            corner,
            a,
            b,
            share,
            about,
            off,
        });
        self.place.least = self.place.least.min(finalists.bound());
    }
}

/// The least way in metres on the inner sphere, by the haversine formula, to a place that is so many
/// degrees away along and up at most, and whose square is that in a plane with [`Corner::across`].
fn on_inner_sphere(square: f64, farthest: f64) -> f64 {
    let half = farthest.to_radians() / 2.0;
    INNER_DEGREE * (1.0 - half * half / 6.0).max(0.0) * square.sqrt()
}

/// The way from that place to the farther end of the piece, or more.
fn farther_end(a: Coord<f64>, b: Coord<f64>, there: Coord<f64>) -> f64 {
    at_most(a - there).max(at_most(b - there))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers up to so much either way, the same at each run.
    fn randoms() -> impl FnMut(f64) -> f64 {
        let mut state = 1u64;
        move |most| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((state >> 33) as f64 / f64::from(1u32 << 31) * 2.0 - 1.0) * most
        }
    }

    /// The distance of two lines, which is no more than that between any two of the points spread over
    /// them, and no less than the gaps between those points allow.
    fn nearest_of_their_points(a: &LineString<f64>, b: &LineString<f64>, case: usize) -> f64 {
        let spread = |l: &LineString<f64>| -> Vec<Point<f64>> {
            let on = |s: Line<f64>| {
                (0..=24).map(move |i| Point(s.start + s.delta() * (f64::from(i) / 24.0)))
            };
            l.lines().flat_map(on).collect()
        };
        let (p, q) = (spread(a), spread(b));
        let metres = metres_between(&a.clone().into(), &b.clone().into()).unwrap();
        let pairs = p
            .iter()
            .flat_map(|p| q.iter().map(|q| Geodesic.distance(*p, *q)));
        let nearest = pairs.fold(f64::INFINITY, f64::min);
        let gap = |spread: &[Point<f64>]| {
            let gaps = spread.windows(2).map(|w| Geodesic.distance(w[0], w[1]));
            gaps.fold(0.0, f64::max)
        };
        assert!(
            metres >= nearest - gap(&p) - gap(&q) && metres <= nearest * (1.0 + 1e-9),
            "case {case}: {metres}, not {nearest}"
        );
        metres
    }

    /// Spec (OGC 22-047r1, 10.9.15): no two points of the shapes are nearer to each other than the
    /// distance. Lines of three points, from streets to continents, up to the poles and across the
    /// 180th meridian, against pairs of points spread over them.
    #[test]
    fn no_two_points_are_nearer_than_the_distance() {
        let mut random = randoms();
        let mut apart = 0;
        for case in 0..240 {
            let size = [0.01, 1.0, 12.0, 60.0][case % 4];
            // About the 180th meridian one line is given a whole turn further west.
            let (middle, turn) = [(180.0, 360.0), (0.0, 0.0)][case / 4 % 2];
            let latitude = random(89.0);
            let mut line = |x: f64| {
                let points = (0..3).map(|_| {
                    let x = x + random(size);
                    [x, (latitude + random(size)).clamp(-90.0, 90.0)]
                });
                LineString::from(points.collect::<Vec<_>>())
            };
            let [a, b] = [line(middle), line(middle - turn)];
            let metres = nearest_of_their_points(&a, &b, case);
            apart += u32::from(metres > 0.0);
        }
        assert!(apart > 50, "{apart} pairs lie apart");
    }

    /// Spec (OGC 22-047r1, 10.9.15), for boxes from a street to a continent, some of them up to a pole,
    /// for one parallel or two sides of such a box: their sides are not cut in pieces.
    #[test]
    fn no_two_points_of_wide_boxes_are_nearer_than_the_distance() {
        let mut random = randoms();
        let mut apart = 0;
        for case in 0..240 {
            let mut outline = || {
                let [x, y] = [random(180.0), random(90.0)];
                let [wide, high] = [350.0, 120.0].map(|most| most * (random(0.5) + 0.5).powi(4));
                let up = if case % 5 == 0 {
                    90.0
                } else {
                    (y + high).min(90.0)
                };
                let around = [[x, y], [x + wide, y], [x + wide, up], [x, up], [x, y]];
                LineString::from(around[..[5, 2, 3][case % 3]].to_vec())
            };
            let [a, b] = [outline(), outline()];
            apart += u32::from(nearest_of_their_points(&a, &b, case) > 0.0);
        }
        assert!(apart > 100, "{apart} pairs lie apart");
    }

    /// What the first search rests on: up to 15,000 km the formula is off by less than `OFF`, from a
    /// step to half the globe, at every latitude, but for a nanometre of rounding.
    #[test]
    fn the_formula_is_off_by_less_than_it_is_trusted() {
        let mut apart = 0;
        for i in 0..30_000 {
            let share = |step: f64| (f64::from(i) * step).fract();
            let at = geo::coord! { x: 0.0, y: share(0.754_877_666) * 180.0 - 90.0 };
            let size = 10f64.powf(share(0.569_840_291) * 6.3 - 4.0);
            let there = geo::coord! {
                x: (share(0.618_033_989) * 2.0 - 1.0) * size,
                y: ((share(0.414_213_562) * 2.0 - 1.0) * size).clamp(-90.0 - at.y, 90.0 - at.y),
            };
            let metres = Geodesic.distance(Point(at), Point(at + there));
            let corner = Place {
                at,
                trig: at.y.to_radians().sin_cos(),
                least: f64::INFINITY,
            };
            let (about, _) = corner.about(there, corner.latitude(there));
            assert!(
                (about - metres).abs() <= OFF / 2.0 * metres + 1e-9,
                "{at:?} {there:?}: {about}, not {metres}"
            );
            apart += u32::from(metres > 1e6 && metres < 1.4e7);
        }
        assert!(apart > 3_000, "{apart} far apart");
    }

    fn metres(a: &str, b: &str) -> Option<f64> {
        use wkt::TryFromWkt;
        let [a, b] = [a, b].map(|text| Geometry::try_from_wkt_str(text).unwrap());
        metres_between(&a, &b)
    }

    /// Spec (OGC 22-047r1, 10.9.15), for pairs in which another place looks nearest at first. The metres
    /// are the least of GeographicLib's distances between points of the two.
    #[test]
    fn the_nearest_place_is_not_where_it_looks() {
        for (what, a, b, least) in [
            // A degree of latitude is shortest at the equator (WGS 84): 160 m less than from any corner.
            (
                "between the corners",
                "LINESTRING(-160 -13, 160 7)",
                "LINESTRING(-160 -7, 160 13)",
                662_175.694,
            ),
            // All along it is nearly as far; on the equator, where the look begins, it is farthest.
            (
                "a meridian 89.8 degrees away",
                "POINT(0 0)",
                "LINESTRING(89.8 0, 89.8 90)",
                9_994_582.708,
            ),
            (
                "a side that goes far round",
                "POINT(-101 3)",
                "LINESTRING(53 6, 217 -90)",
                9_692_704.748,
            ),
            (
                "a step that is small, and still gains",
                "POINT(135 46)",
                "LINESTRING(31 49, 138 -40)",
                6_685_521.831,
            ),
            (
                "nearly 15,000 km",
                "LINESTRING(-2 26, 25 32)",
                "LINESTRING(200 13, 213 5)",
                14_919_312.553,
            ),
            (
                "in a hole",
                "POLYGON((0 0, 10 0, 10 10, 0 10, 0 0), (2 2, 5 4, 8 2, 8 8, 2 8, 2 2))",
                "LINESTRING(4 4.5, 6 4.5)",
                55_290.191,
            ),
            (
                "leapt over by the latitude alone",
                "MULTIPOINT((-113 90), (-109 84), (-114 89))",
                "MULTIPOINT((-115 82), (-114 87), (-118 89))",
                7_795.724,
            ),
            (
                "a box that ends near a pole",
                "LINESTRING(-29 -55, -39 -90)",
                "LINESTRING(-58 -87, -148 27)",
                113_482.741,
            ),
        ] {
            for found in [metres(a, b), metres(b, a)] {
                assert!(
                    (found.unwrap() - least).abs() < 1.0,
                    "{what}: {found:?}, not {least}"
                );
            }
        }
    }

    /// Spec (OGC 22-047r1, 10.9.15), for shapes of many points, where the walk passes over places:
    /// no two corners are nearer to each other than the distance, and it is nearer than they by no more
    /// than the gaps between them. As rings, and as crowds of the same points in scattered order.
    #[test]
    fn no_two_corners_of_many_are_nearer_than_the_distance() {
        for case in 0..60 {
            let vary = |step: f64| (f64::from(case) * step).fract();
            let size = [0.001, 0.2, 3.0][case as usize % 3];
            let ring = |x: f64, y: f64, n: u32| {
                let points = (0..=n).map(|i| {
                    let turn = f64::from(i % n) / f64::from(n) * std::f64::consts::TAU;
                    let r = size * (1.0 + 0.2 * (turn * 5.0 + vary(0.37) * 6.0).sin());
                    [x + r * turn.cos(), y + r * turn.sin()]
                });
                LineString::from(points.collect::<Vec<_>>())
            };
            let turn = vary(0.618_033_989) * std::f64::consts::TAU;
            let far = size * (2.6 + 12.0 * vary(0.754_877_666));
            let y = vary(0.569_840_291) * 80.0 - 40.0;
            let a = ring(11.0, y, 80);
            let b = ring(11.0 + far * turn.cos(), y + far * turn.sin(), 130);
            let corners = a
                .points()
                .flat_map(|p| b.points().map(move |q| Geodesic.distance(p, q)));
            let nearest = corners.fold(f64::INFINITY, f64::min);
            let gap = |l: &LineString<f64>| {
                l.lines()
                    .map(|s| Geodesic.distance(Point(s.start), Point(s.end)))
                    .fold(0.0, f64::max)
            };
            let gaps = gap(&a) + gap(&b);
            let crowd = |l: &LineString<f64>| -> Geometry<f64> {
                let scattered = (0..l.0.len()).map(|i| Point(l.0[i * 37 % l.0.len()]));
                geo::MultiPoint::from_iter(scattered).into()
            };
            for (what, a, b) in [
                ("crowds", crowd(&a), crowd(&b)),
                ("rings", a.into(), b.into()),
            ] {
                let metres = metres_between(&a, &b).unwrap();
                assert!(
                    metres <= nearest * (1.0 + 1e-9) && metres >= nearest - gaps,
                    "{what}, case {case}: {metres}, not {nearest}"
                );
            }
        }
    }

    /// A place on a side but for the rounding of its coordinates is no way off, alone or in a crowd
    /// whose other places lie farther.
    #[test]
    fn a_place_on_a_side_but_for_rounding_is_at_it() {
        for (places, side) in [
            ("POINT(4.34 48.7)", "LINESTRING(5.4 48.6, 3.28 48.8)"),
            ("POINT(19.5 28.6)", "LINESTRING(18.3 30.2, 21.9 25.4)"),
            (
                "MULTIPOINT((2.1 8.6), (2.1 7.6), (2.1 6.6), (2.1 5.6), (2.1 4.6), (2.1 3.6), (2.1 2.6), (2.1 1.6), (2.1 0.6))",
                "LINESTRING(0 0, 7 2)",
            ),
        ] {
            for found in [metres(places, side), metres(side, places)] {
                assert!(found.is_some_and(|m| m < 1e-6), "{places}: {found:?}");
            }
        }
    }

    /// Spec (OGC 22-047r1, 10.9.15), for shapes nearly opposite on the globe, where the distance is
    /// least at the ends of the sides: it is no more than that between any two corners.
    #[test]
    fn nearly_opposite_lines_are_no_farther_than_their_corners() {
        let [a, b] = [
            [[1.94, -40.75], [0.68, -37.46]],
            [[181.63, 37.62], [179.58, 39.44]],
        ]
        .map(|line| LineString::from(line.to_vec()));
        let corners = a
            .points()
            .flat_map(|p| b.points().map(move |q| Geodesic.distance(p, q)));
        let nearest = corners.fold(f64::INFINITY, f64::min);
        let metres = metres_between(&a.into(), &b.into()).unwrap();
        assert!(metres <= nearest * (1.0 + 1e-9), "{metres}, not {nearest}");
    }

    /// A shape is at the same place after a whole turn: these meet.
    #[test]
    fn longitudes_go_on_past_a_turn() {
        for (a, b) in [
            (
                "POINT(-179 0)",
                "POLYGON((180 -1, 182 -1, 182 1, 180 1, 180 -1))",
            ),
            ("LINESTRING(179 0, 181 0)", "LINESTRING(-180 -1, -180 1)"),
            ("POINT(0 0)", "MULTIPOINT((1440 0), (1 0))"),
        ] {
            assert_eq!(metres(a, b), Some(0.0), "{a} and {b}");
            assert_eq!(metres(b, a), Some(0.0), "{b} and {a}");
        }
    }

    /// There is no place past a pole, and none at a coordinate that isn't a number.
    #[test]
    fn a_place_off_the_globe_has_no_distance() {
        assert_eq!(metres("POINT(0 0)", "POINT(1 91)"), None);
        assert_eq!(
            metres("LINESTRING(0 0, 1 1)", "LINESTRING(5 5, 6 -90.5)"),
            None
        );
        let nowhere = Point::new(f64::NAN, 1.0).into();
        assert_eq!(metres_between(&Point::new(0.0, 0.0).into(), &nowhere), None);
    }
}

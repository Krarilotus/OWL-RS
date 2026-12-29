# /// script
# requires-python = ">=3.11"
# dependencies = ["shapely==2.1.2", "pyproj==3.7.2", "geographiclib==2.1"]
# ///
"""Other libraries beside the table of GeoSPARQL cases (crates/nrese-sparql/tests/it/geosparql_values.tsv).

GEOS (shapely) answers in the plane; PROJ's geodesics (pyproj) and GeographicLib answer in metres on WGS 84. Each line of
the table is worked out from the standard; this says where a library answers otherwise, and what it can't be asked.
PROJ's geodesics are GeographicLib's method, so the two are one opinion on a distance, not two. An answer that comes
from a rule of the standard alone (a kind, a reference system, an error) is not asked of a library.

    uv run scripts/geosparql-values.py [TABLE]
"""
import math
import re
import sys
from pathlib import Path

import geographiclib
import pyproj
import shapely
from geographiclib.geodesic import Geodesic
from shapely import wkt

TABLE = Path(__file__).parent.parent / "crates/nrese-sparql/tests/it/geosparql_values.tsv"
GEOD = pyproj.Geod(ellps="WGS84")
PLANAR = {
    "centroid": shapely.centroid, "envelope": shapely.envelope, "convexHull": shapely.convex_hull,
    "boundary": shapely.boundary, "intersection": shapely.intersection, "union": shapely.union,
    "difference": shapely.difference, "symDifference": shapely.symmetric_difference,
}


class NotAsked(Exception):
    """No library has a say in this."""


def shape(text):
    """The shape of `{...}` with longitude first, and the code of its system (None: CRS84)."""
    code, _, body = text.rpartition(":")
    if not body:
        return shapely.GeometryCollection(), code
    read = wkt.loads(body)
    if code == "4326":
        read = shapely.transform(read, lambda c: c[:, ::-1])
    return read, code


def metres_apart(a, b):
    """The least geodesic distance between two shapes: each side walked in degrees, then narrowed down."""
    if a.intersects(b):
        return 0.0
    if a.geom_type == "MultiPoint":
        return min(metres_apart(point, b) for point in a.geoms)
    if a.geom_type != "Point":
        a, b = b, a
    if a.geom_type != "Point":
        raise NotAsked
    lon, lat = a.x, a.y

    def to(line, share):
        p = line.interpolate(share, normalized=True)
        return GEOD.inv(lon, lat, p.x, p.y)[2]

    best = math.inf
    for part in getattr(b, "geoms", [b]):
        if part.geom_type == "Point":
            best = min(best, GEOD.inv(lon, lat, part.x, part.y)[2])
            continue
        for ring in ([part.exterior, *part.interiors] if part.geom_type == "Polygon" else [part]):
            corners = list(ring.coords)
            for ends in zip(corners, corners[1:]):
                side, n = shapely.LineString(ends), 200
                at = min(range(n + 1), key=lambda i: to(side, i / n)) / n
                low, high = max(0.0, at - 1 / n), min(1.0, at + 1 / n)
                for _ in range(60):
                    third = (high - low) / 3
                    if to(side, low + third) <= to(side, high - third):
                        high -= third
                    else:
                        low += third
                best = min(best, to(side, at), to(side, (low + high) / 2))
    return best


def number(name, shapes, unit):
    (a, code), geographic = shapes[0], shapes[0][1] in ("", "4326")
    if a.is_empty or (name == "distance" and shapes[1][0].is_empty):
        raise NotAsked
    if name == "distance":
        b = shapes[1][0]
        if unit == "metre" and geographic:
            return metres_apart(a, b)
        return a.distance(b) * (math.pi / 180 if unit == "radian" else 1)
    if name == "area":
        if not geographic:
            return a.area
        if a.area == 0 or "Polygon" not in a.geom_type:
            return 0.0
        ring = Geodesic.WGS84.Polygon()
        for lon, lat in list(a.exterior.coords)[:-1]:
            ring.AddPoint(lat, lon)
        return abs(ring.Compute(False, True)[2])
    if name == "length":
        if a.geom_type == "GeometryCollection":  # the libraries add lines and boundaries up
            raise NotAsked
        return GEOD.geometry_length(a) if geographic else a.length
    raise NotAsked


def answer(expression):
    called = re.fullmatch(r"geof:(\w+)\((.*)\)", expression)
    name, arguments = called.groups()
    inner = re.fullmatch(r"(geof:\w+\(.*\))", arguments)
    if name == "isEmpty":
        read = answer(arguments) if inner else shape(arguments.strip("{}"))[0]
        return "true" if read.is_empty else "false"
    shapes = [shape(s) for s in re.findall(r"\{([^}]*)\}", arguments)]
    if inner or "geof:" in arguments or name in ("getSRID", "asWKT"):
        raise NotAsked
    if name in PLANAR:
        return PLANAR[name](*(s for s, _ in shapes))
    if name == "sfEquals":
        return "true" if shapes[0][0].equals(shapes[1][0]) else "false"
    if name == "dimension":
        return str(shapely.get_dimensions(shapes[0][0]))
    return number(name, shapes, arguments.rpartition("uom:")[2])


def main():
    table = Path(sys.argv[1]) if len(sys.argv) > 1 else TABLE
    print(f"shapely {shapely.__version__} with GEOS {shapely.geos_version_string}; pyproj {pyproj.__version__} with "
          f"PROJ {pyproj.proj_version_str}; GeographicLib {geographiclib.__version__}")
    agree, other, not_asked = 0, 0, []
    for line in table.read_text(encoding="utf-8").splitlines():
        if line.startswith("#"):
            continue
        clause, expression, kind, expected, share, *_ = line.split("\t")
        try:
            found = answer(expression)
        except NotAsked:
            not_asked.append(expression)
            continue
        if kind == "number":
            same = abs(found - float(expected)) <= float(share) * abs(float(expected))
        elif kind == "shape":
            same = shapely.equals_exact(found.normalize(), shape(expected.strip("{}"))[0].normalize(), 1e-9) \
                or found.equals(shape(expected.strip("{}"))[0])
        else:
            same = found == expected
        agree += same
        if not same:
            other += 1
            print(f"OTHER {clause} {expression}: {found}, the table says {expected}")
    print(f"{agree} as in the table, {other} otherwise, {len(not_asked)} not asked of a library:")
    for expression in not_asked:
        print(f"  {expression}")
    return 1 if other else 0


if __name__ == "__main__":
    sys.exit(main())

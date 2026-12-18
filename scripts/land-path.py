#!/usr/bin/env python3
"""Draws Natural Earth's 110 m land as one SVG path in the Peers map's view.

Usage: python3 -I scripts/land-path.py ne_110m_land.geojson > ui/src/pages/peers/land.path

The input is `geojson/ne_110m_land.geojson` (public domain) from
https://github.com/nvkelso/natural-earth-vector, at the tag docs/MAP.md names. The projection is
`launcher_types::map::xy`'s: Equal Earth with d3-geo's constants, scaled about the centre of a
1000 x 487 view, north up. Each ring becomes a move to its first point, lines relative to it in
whole pixels, and a close; a point that rounds onto the one before it is dropped, and so is a
ring left with fewer than 3 points.
"""

import json
import math
import sys

A1, A2, A3, A4 = 1.340264, -0.081106, 0.000893, 0.003796
M = math.sqrt(3) / 2
SCALE = 500 * M * A1 / math.pi


def project(lon, lat):
    """A point of the view, rounded to the pixel."""
    l = math.asin(M * math.sin(math.radians(lat)))
    l2, l6 = l * l, l**6
    x = math.radians(lon) * math.cos(l) / (M * (A1 + 3 * A2 * l2 + l6 * (7 * A3 + 9 * A4 * l2)))
    y = l * (A1 + A2 * l2 + l6 * (A3 + A4 * l2))
    return round(500 + SCALE * x), round(243.5 - SCALE * y)


def ring(points):
    """One closed ring, `M x y`, relative lines and `z`, or "" when it rounds to a sliver."""
    at = [project(lon, lat) for lon, lat in points]
    kept = [at[0]] + [b for a, b in zip(at, at[1:]) if a != b]
    if len(set(kept)) < 3:
        return ""
    steps = " ".join(f"{b[0] - a[0]} {b[1] - a[1]}" for a, b in zip(kept, kept[1:]))
    # A minus sign separates numbers in SVG path data, so the space before one can go.
    return f"M{kept[0][0]} {kept[0][1]}l{steps}z".replace(" -", "-")


def main(path):
    with open(path, encoding="utf-8") as file:
        land = json.load(file)
    rings = []
    for feature in land["features"]:
        geometry = feature["geometry"]
        polygons = geometry["coordinates"]
        if geometry["type"] == "Polygon":
            polygons = [polygons]
        for polygon in polygons:
            rings.extend(ring(points) for points in polygon)
    sys.stdout.write("".join(rings) + "\n")


if __name__ == "__main__":
    main(sys.argv[1])

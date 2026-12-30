"""Render images/social-preview.png: "cluster" in studless bricks with heatmap
colors, in front of a network of nodes. Needs Blender 5.x; uses the GPU on macOS.

Render at twice the size, then scale down to the 1280x640 GitHub expects:

  blender -b -P images/social-preview.py -- "$TMPDIR/preview.png" 2560 512
  sips -z 640 1280 "$TMPDIR/preview.png" --out images/social-preview.png
"""
import bpy, math, random, sys
from mathutils import Vector

args = sys.argv[sys.argv.index("--") + 1:]
OUT, W, SAMPLES = args[0], int(args[1]) if len(args) > 1 else 1280, int(args[2]) if len(args) > 2 else 256
rnd = random.Random(7)

GLYPHS = {
    "c": ["######", "######", "##....", "##....", "##....", "##....", "######", "######"],
    "l": ["##"] * 11,
    "u": ["##..##"] * 6 + ["######"] * 2,
    "s": ["######", "######", "##....", "######", "######", "....##", "######", "######"],
    "t": [".##..", ".##..", "#####", "#####", ".##..", ".##..", ".##..", ".##..", ".####", ".####"],
    "e": ["######", "######", "##..##", "######", "######", "##....", "######", "######"],
    "r": ["######", "######", "##....", "##....", "##....", "##....", "##....", "##...."],
}
WORD, GAP, ROW_H, LAYERS, LAYER_D = "cluster", 1.7, 1.0, 2, 1.5
WIDTH = sum(len(GLYPHS[ch][0]) for ch in WORD) + GAP * (len(WORD) - 1)
HEIGHT = 10 * ROW_H

HEAT = [(0.00, "2b3fd6"), (0.18, "1488f0"), (0.34, "10c3c8"), (0.50, "35c95a"),
        (0.66, "f5d020"), (0.82, "ff8a1a"), (1.00, "ee2b2b")]

def linear(hexa):
    vals = [int(hexa[i:i + 2], 16) / 255 for i in (0, 2, 4)]
    return [v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4 for v in vals]

def heat(t):
    t = min(1, max(0, t))
    for (a, ca), (b, cb) in zip(HEAT, HEAT[1:]):
        if t <= b:
            f = (t - a) / (b - a)
            return [x + (y - x) * f for x, y in zip(linear(ca), linear(cb))]

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene

def material(name, rough, emit=0.0, coat=0.0, metallic=0.0, color=None):
    m = bpy.data.materials.new(name)
    m.use_nodes = True
    nt = m.node_tree
    b = next(n for n in nt.nodes if n.type == "BSDF_PRINCIPLED")
    b.inputs["Roughness"].default_value = rough
    b.inputs["Metallic"].default_value = metallic
    b.inputs["Coat Weight"].default_value = coat
    b.inputs["Coat Roughness"].default_value = 0.08
    if color:
        b.inputs["Base Color"].default_value = (*color, 1)
    else:
        info = nt.nodes.new("ShaderNodeObjectInfo")
        nt.links.new(info.outputs["Color"], b.inputs["Base Color"])
        if emit:
            nt.links.new(info.outputs["Color"], b.inputs["Emission Color"])
            b.inputs["Emission Strength"].default_value = emit
    return m

plastic = material("plastic", 0.28, coat=0.5)
node_mat = material("node", 0.35, emit=0.55)
edge_mat = material("edge", 0.5, emit=0.6)

bpy.ops.mesh.primitive_cube_add(size=1)
cube = bpy.context.object.data
bpy.data.objects.remove(bpy.context.object)

def box(loc, size, color, mat, bevel, rot=(0, 0, 0)):
    mesh = cube.copy()
    for v in mesh.vertices:
        v.co = Vector(v.co[i] * size[i] for i in range(3))
    o = bpy.data.objects.new("box", mesh)
    o.location, o.rotation_euler, o.color = loc, rot, (*color, 1)
    mesh.materials.append(mat)
    mod = o.modifiers.new("bevel", "BEVEL")
    mod.width, mod.segments = bevel, 4
    for p in mesh.polygons:
        p.use_smooth = True
    mod.harden_normals = True
    scene.collection.objects.link(o)
    return o

def split(run, joints_below):
    """Cut a run of cells into bricks whose joints avoid those in the row below."""
    start, n = run
    best = None
    for _ in range(40):
        cuts, x = [], 0
        while x < n:
            x += min(n - x, rnd.choice([1, 2, 2, 3, 3, 4]))
            cuts.append(x)
        clash = sum((start + c) in joints_below for c in cuts[:-1]) + 0.3 * len(cuts)
        if best is None or clash < best[0]:
            best = (clash, cuts)
    out, prev = [], 0
    for c in best[1]:
        out.append((start + prev, c - prev)); prev = c
    return out

x0 = -WIDTH / 2
for ch in WORD:
    rows = GLYPHS[ch][::-1]
    for layer in range(LAYERS):
        joints = set()
        for r, row in enumerate(rows):
            runs, x = [], 0
            while x < len(row):
                if row[x] == "#":
                    e = x
                    while e < len(row) and row[e] == "#": e += 1
                    runs.append((x, e - x)); x = e
                else: x += 1
            new = set()
            for run in runs:
                for bx, bw in split(run, joints):
                    new.add(bx + bw)
                    cx, cz = x0 + bx + bw / 2, (r + 0.5) * ROW_H
                    t = (cx + WIDTH / 2) / WIDTH * 0.95 + cz / HEIGHT * 0.12 - 0.03
                    c = heat(t + rnd.uniform(-0.025, 0.025))
                    box((cx, layer * LAYER_D + LAYER_D / 2, cz), (bw - 0.05, LAYER_D - 0.05, ROW_H - 0.05), c, plastic, 0.075)
            joints = new
    x0 += len(rows[0]) + GAP

# Network behind the word.
pts = []
while len(pts) < 120:
    p = Vector((rnd.uniform(-58, 58), rnd.uniform(8, 52), rnd.uniform(1.2, 24)))
    if all((p - q).length > 4.6 for q in pts): pts.append(p)
def tint(p): return heat((p.x + 44) / 88 + rnd.uniform(-0.04, 0.04))
for p in pts:
    s = rnd.choice([0.55, 0.7, 0.7, 0.95, 1.35])
    box(p, (s, s, s), tint(p), node_mat, s * 0.14, [rnd.uniform(0, math.pi) for _ in range(3)])
seen = set()
for i, p in enumerate(pts):
    for j in sorted(range(len(pts)), key=lambda j: (pts[j] - p).length)[1:4]:
        if (min(i, j), max(i, j)) in seen or (pts[j] - p).length > 15: continue
        seen.add((min(i, j), max(i, j)))
        cu = bpy.data.curves.new("edge", "CURVE"); cu.dimensions = "3D"; cu.bevel_depth = 0.055
        sp = cu.splines.new("POLY"); sp.points.add(1)
        sp.points[0].co, sp.points[1].co = (*p, 1), (*pts[j], 1)
        cu.materials.append(edge_mat)
        o = bpy.data.objects.new("edge", cu)
        o.color = (*[v * 0.45 for v in tint((p + pts[j]) / 2)], 1)
        scene.collection.objects.link(o)

bpy.ops.mesh.primitive_plane_add(size=600)
bpy.context.object.data.materials.append(material("floor", 0.22, color=linear("0d1018")))

def area(loc, target, size, power, color=(1, 1, 1)):
    l = bpy.data.lights.new("area", "AREA"); l.size, l.energy, l.color = size, power, color
    o = bpy.data.objects.new("area", l); o.location = loc
    o.rotation_euler = (Vector(target) - Vector(loc)).to_track_quat("-Z", "Y").to_euler()
    scene.collection.objects.link(o)
    return o
area((-20, -34, 34), (0, 0, 4), 22, 24000)
area((30, -26, 16), (4, 0, 4), 18, 9000, (1, 0.9, 0.8))
area((0, 16, 30), (0, 0, 5), 24, 11000, (0.75, 0.85, 1)).visible_glossy = False

world = bpy.data.worlds.new("w"); scene.world = world; world.use_nodes = True
bg = next(n for n in world.node_tree.nodes if n.type == "BACKGROUND")
bg.inputs[0].default_value, bg.inputs[1].default_value = (*linear("10141f"), 1), 0.7

cam = bpy.data.cameras.new("cam"); cam.lens = 38
co = bpy.data.objects.new("cam", cam); scene.collection.objects.link(co); scene.camera = co
target, az, el, dist = Vector((-1.3, 1, 5.3)), math.radians(-13), math.radians(15.5), 60.5
co.location = target + dist * Vector((math.sin(az) * math.cos(el), -math.cos(az) * math.cos(el), math.sin(el)))
co.rotation_euler = (target - co.location).to_track_quat("-Z", "Y").to_euler()
cam.dof.use_dof, cam.dof.focus_distance, cam.dof.aperture_fstop = True, dist - 1, 0.22

scene.render.engine = "CYCLES"
if sys.platform == "darwin":
    prefs = bpy.context.preferences.addons["cycles"].preferences
    prefs.compute_device_type = "METAL"; prefs.get_devices()
    for d in prefs.devices: d.use = d.type == "METAL"
    scene.cycles.device = "GPU"
scene.cycles.samples = SAMPLES; scene.cycles.use_denoising = True
scene.view_settings.view_transform = "Khronos PBR Neutral"
r = scene.render
r.resolution_x, r.resolution_y, r.resolution_percentage = W, W // 2, 100
r.image_settings.file_format = "PNG"; r.filepath = OUT
bpy.ops.render.render(write_still=True)

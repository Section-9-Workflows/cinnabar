#!/usr/bin/env python3
"""Replay the wood picker against captured real neighbourhoods.

Line-for-line port of route_costs and the selection loop in
crates/poulygon-launcher/src/play/gear/menu.rs, plus tree_cells in
gear/terrain.rs, over the block grid captured by gear/picker_capture.rs.
Only real captured records are read; no terrain is generated.
"""
import base64
import collections
import gzip
import json
import math
import sys

PLANNED_DROP = 3.0
NAV_RADIUS = 16
NAV_MAX_NODES = 2048
ARRIVAL_DISTANCE = 0.15
ROUTE_RADIUS = 24
ROUTE_EXPANSIONS = 1200
MAX_DROP = 2.0
PLAYER_HEIGHT = 1.8
PLAYER_RADIUS = 0.3
SCAN_RADIUS = 12
INTERACTION_DISTANCE = 3.4


def is_log(ident):
    return ident is not None and ident.startswith("minecraft:") and ident.endswith("_log") and "stripped" not in ident


def is_constructed(ident):
    if ident is None:
        return False
    if ident.startswith("minecraft:") and ident.endswith("_planks"):
        return True
    if ident.startswith("minecraft:") and ident.endswith("_door") and "iron" not in ident and "copper" not in ident:
        return True
    for suffix in ("_fence", "_fence_gate", "_wall", "_trapdoor", "_stairs", "_slab", "_bricks", "_glass", "_glass_pane", "_bed", "_wool", "_carpet", "_concrete", "_terracotta", "_sign", "_hanging_sign"):
        if ident.endswith(suffix):
            return True
    return ident in {
        "minecraft:fence", "minecraft:fence_gate", "minecraft:cobblestone", "minecraft:stonebrick",
        "minecraft:brick_block", "minecraft:glass", "minecraft:glass_pane", "minecraft:bed",
        "minecraft:chest", "minecraft:trapped_chest", "minecraft:ender_chest", "minecraft:barrel",
        "minecraft:furnace", "minecraft:lit_furnace", "minecraft:blast_furnace", "minecraft:smoker",
        "minecraft:crafting_table", "minecraft:bookshelf", "minecraft:iron_bars", "minecraft:lantern",
        "minecraft:soul_lantern", "minecraft:torch", "minecraft:farmland", "minecraft:hay_block",
        "minecraft:anvil", "minecraft:enchanting_table", "minecraft:brewing_stand", "minecraft:beacon",
        "minecraft:shulker_box",
    }


class Grid:
    def __init__(self, neighbourhood):
        n = neighbourhood
        raw = gzip.decompress(base64.b64decode(n["data"]))
        runs = [(int.from_bytes(raw[i:i + 2], "little"), int.from_bytes(raw[i + 2:i + 4], "little"))
                for i in range(0, len(raw), 4)]
        cells = []
        for idx, count in runs:
            cells.extend([n["palette"][idx]] * count)
        self.origin = n["origin"]
        self.dims = n["dims"]
        self.cells = cells
        assert len(cells) == self.dims[0] * self.dims[1] * self.dims[2]

    @classmethod
    def from_capture(cls, neighbourhood):
        """Real picker_capture neighbourhood: origin is the feet cell at the
        centre of the 25x15x25 box, iterated dy -6..=8 then dx/dz -12..=12."""
        grid = cls.__new__(cls)
        n = neighbourhood
        raw = gzip.decompress(base64.b64decode(n["data"]))
        runs = [(int.from_bytes(raw[i:i + 2], "little"), int.from_bytes(raw[i + 2:i + 4], "little"))
                for i in range(0, len(raw), 4)]
        cells = []
        for idx, count in runs:
            cells.extend([n["palette"][idx]] * count)
        grid.origin = n["origin"]
        grid.dims = n["dims"]
        grid.cells = cells
        grid.centered = True
        assert len(cells) == grid.dims[0] * grid.dims[1] * grid.dims[2]
        return grid

    def at(self, p):
        dx, dy, dz = p[0] - self.origin[0] + self.dims[0] // 2, p[1] - self.origin[1] + 6, p[2] - self.origin[2] + self.dims[2] // 2
        if not getattr(self, "centered", False):
            dx = p[0] - self.origin[0]
            dz = p[2] - self.origin[2]
            dy = p[1] - self.origin[1] + 6
        if not (0 <= dx < self.dims[0] and 0 <= dy < self.dims[1] and 0 <= dz < self.dims[2]):
            return None
        return self.cells[(dy * self.dims[0] + dx) * self.dims[2] + dz]

    def solid(self, p):
        ident = self.at(p)
        return ident is not None and ident not in ("minecraft:air", "minecraft:unknown")

    def boxes(self, bounds):
        lo, hi = bounds
        out = []
        for x in range(math.floor(lo[0]), math.floor(hi[0]) + 1):
            for y in range(math.floor(lo[1]), math.floor(hi[1]) + 1):
                for z in range(math.floor(lo[2]), math.floor(hi[2]) + 1):
                    ident = self.at([x, y, z])
                    if ident is None:
                        return None
                    if ident != "minecraft:air":
                        out.append(([x, y, z], [x + 1, y + 1, z + 1], ident))
        return out


def overlaps(a, b):
    return all(a[0][i] < b[1][i] and b[0][i] < a[1][i] for i in range(3))


def obstructs(bounds, shape):
    lo, hi = bounds
    slo, shi = shape
    ox = min(hi[0], shi[0]) - max(lo[0], slo[0])
    oy = min(hi[1], shi[1]) - max(lo[1], slo[1])
    oz = min(hi[2], shi[2]) - max(lo[2], slo[2])
    return ox > 0.0001 and oy > 0.0001 and oz > 0.0001 and ox * ox + oy * oy + oz * oz > 0.0001 ** 2


def body(p, height=PLAYER_HEIGHT):
    return ([p[0] - PLAYER_RADIUS, p[1] + 0.02, p[2] - PLAYER_RADIUS],
            [p[0] + PLAYER_RADIUS, p[1] + height, p[2] + PLAYER_RADIUS])


def standing(grid, x, z, from_y, max_drop=MAX_DROP):
    footprint = body([x, from_y, z])
    column = ([footprint[0][0], from_y - max_drop - 0.05, footprint[0][2]],
              [footprint[1][0], from_y + 1.05, footprint[1][2]])
    boxes = grid.boxes(column)
    if boxes is None:
        return None
    candidates = sorted({s[1][1] for s in boxes if overlaps(column, s[:2])}, reverse=True)
    for y in candidates:
        if y > from_y + 1.01 or y < from_y - max_drop - 0.01:
            continue
        p = [x, y, z]
        bounds = body(p)
        collisions = grid.boxes(bounds)
        if collisions is None or any(obstructs(bounds, s[:2]) for s in collisions):
            continue
        unsafe = False
        for bx in range(math.floor(bounds[0][0]), math.floor(bounds[1][0]) + 1):
            for bz in range(math.floor(bounds[0][2]), math.floor(bounds[1][2]) + 1):
                for by in range(math.floor(y - 0.05), math.floor(y + 1.79) + 1):
                    ident = grid.at([bx, by, bz])
                    if ident is None or ident in ("minecraft:water", "minecraft:flowing_water"):
                        unsafe = True
        if not unsafe:
            return p
    return None


def passage_with_drop(grid, frm, to, max_drop=MAX_DROP):
    """Port of navigation::checked_passage_inner; returns the `jump` flag."""
    landing = standing(grid, to[0], to[2], frm[1], max_drop)
    if landing is None or abs(landing[1] - to[1]) > 0.12:
        return None
    rise = to[1] - frm[1]
    jump = rise > 0.55
    bottom = max(frm[1], to[1])
    sweep = ([min(frm[0], to[0]) - 0.3, bottom + 0.02, min(frm[2], to[2]) - 0.3],
             [max(frm[0], to[0]) + 0.3, bottom + 1.8, max(frm[2], to[2]) + 0.3])
    boxes = grid.boxes(sweep)
    if boxes is None or any(obstructs(sweep, s[:2]) for s in boxes):
        return None
    if jump:
        head = ([frm[0] - 0.3, frm[1] + 1.8, frm[2] - 0.3],
                [frm[0] + 0.3, frm[1] + 2.95, frm[2] + 0.3])
        boxes = grid.boxes(head)
        if boxes is None or any(obstructs(head, s[:2]) for s in boxes):
            return None
    return jump


def natural_dig_step(grid, frm, nx, nz):
    """Port of menu::natural_dig_step: a one-block step cut into natural ground."""
    for feet_y in (frm[1], frm[1] + 1., frm[1] - 1.):
        support_y = math.floor(feet_y - 0.05)
        support = [nx, support_y, nz]
        if not natural_solid(grid.at(support)) or constructed_near(grid, support, 2) or first_constructed(grid, support):
            continue
        cuts = 0.0
        feasible = True
        for cy in (support_y + 1, support_y + 2):
            cell = [nx, cy, nz]
            ident = grid.at(cell)
            if ident is None or ident == "minecraft:air":
                continue
            diggable_here = natural_solid(ident) or ident.endswith("_leaves")
            near_water = any(
                grid.at([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]]) in
                ("minecraft:water", "minecraft:flowing_water")
                for d in [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)])
            if (not diggable_here or near_water or constructed_near(grid, cell, 2)
                    or first_constructed(grid, cell)):
                feasible = False
                break
            cuts += 1.5 if ident.endswith("_leaves") else 8.0
        if not feasible or cuts == 0.0:
            continue
        landing = [nx + 0.5, support_y + 1.0, nz + 0.5]
        if abs(landing[1] - frm[1]) <= 1.01 and standing(grid, landing[0], landing[2], landing[1], PLANNED_DROP) is not None:
            return (landing, cuts)
    return None


def route_costs(grid, feet):
    costs = {}
    start = standing(grid, feet[0], feet[2], feet[1] + 0.35)
    if start is None:
        return costs
    start_cell = [math.floor(v) for v in start]
    costs[tuple(start_cell)] = 0.0
    frontier = [(0.0, start)]
    dirs = [(1, 0, 1.0), (-1, 0, 1.0), (0, 1, 1.0), (0, -1, 1.0),
            (1, 1, math.sqrt(2)), (1, -1, math.sqrt(2)), (-1, 1, math.sqrt(2)), (-1, -1, math.sqrt(2))]
    expansions = 0
    while frontier:
        cost, frm = min(frontier, key=lambda e: e[0])
        frontier.remove((cost, frm))
        if expansions >= ROUTE_EXPANSIONS:
            break
        expansions += 1
        base = [math.floor(v) for v in frm]
        for dx, dz, step in dirs:
            nx, nz = base[0] + dx, base[2] + dz
            if abs(nx - start_cell[0]) > ROUTE_RADIUS or abs(nz - start_cell[2]) > ROUTE_RADIUS:
                continue
            walked = standing(grid, nx + 0.5, nz + 0.5, frm[1] + 0.35, PLANNED_DROP)
            if walked is not None and passage_with_drop(grid, frm, walked, PLANNED_DROP) is None:
                walked = None
            dig_cost = 0.0
            if walked is None and (dx == 0 or dz == 0):
                dug = natural_dig_step(grid, frm, nx, nz)
                if dug is not None:
                    walked, dig_cost = dug
            if walked is None:
                continue
            to = walked
            if dx != 0 and dz != 0 and diagonal_pit(grid, base, dx, dz, min(frm[1], to[1])):
                continue
            dy = to[1] - frm[1]
            next_cost = cost + step + dig_cost + abs(dy) * 0.8 + (-dy * 0.4 if dy < 0 else 0.0)
            cell = tuple(math.floor(v) for v in to)
            if cell in costs and costs[cell] <= next_cost:
                continue
            costs[cell] = next_cost
            frontier.append((next_cost, to))
    return costs


def natural_solid(ident):
    if ident is None:
        return False
    if ident.startswith("minecraft:") and ident.endswith("_ore"):
        return True
    return ident in {
        "minecraft:dirt", "minecraft:grass_block", "minecraft:grass", "minecraft:coarse_dirt",
        "minecraft:podzol", "minecraft:rooted_dirt", "minecraft:stone", "minecraft:granite",
        "minecraft:diorite", "minecraft:andesite", "minecraft:deepslate", "minecraft:tuff",
        "minecraft:calcite", "minecraft:sandstone", "minecraft:red_sandstone",
    }


def diggable(ident):
    return natural_solid(ident) or (ident is not None and ident.startswith("minecraft:") and ident.endswith("_leaves"))


def solid_ground(ident):
    return ident is not None and ident not in (
        "minecraft:air", "minecraft:water", "minecraft:flowing_water",
        "minecraft:lava", "minecraft:flowing_lava") and not is_constructed(ident)


def dig_candidate(grid, point, dx, dz, drop_limit):
    """Port of navigation::dig_candidate: mine natural blocks/leaves to open a cardinal step."""
    x = math.floor(point[0]) + dx
    z = math.floor(point[2]) + dz
    breaks = []
    for dy in (0, 1, 2):
        cell = [x, math.floor(point[1]) + dy, z]
        ident = grid.at(cell)
        if ident is None:
            return None
        if not diggable(ident):
            continue
        if constructed_near(grid, cell, 2) or first_constructed(grid, cell):
            return None
        breaks.append(cell)
    if not breaks:
        return None
    next_pos = standing(grid, x + 0.5, z + 0.5, point[1], drop_limit)
    if next_pos is None:
        return None
    return (next_pos, breaks)


def diagonal_pit(grid, frm, dx, dz, lower_y):
    """Port of navigation::diagonal_pit."""
    for x, z in [(frm[0] + dx, frm[2]), (frm[0], frm[2] + dz)]:
        if standing_with_drop(grid, x + 0.5, z + 0.5, lower_y, MAX_DROP) is not None:
            continue
        known_air = False
        for down in range(0, int(MAX_DROP) + 2):
            ident = grid.at([x, math.floor(lower_y) - down, z])
            if ident is None or ident in ("minecraft:water", "minecraft:flowing_water"):
                known_air = False
                break
            if ident == "minecraft:air":
                known_air = True
            else:
                known_air = False
                break
        if known_air:
            return True
    return False


def standing_with_drop(grid, x, z, from_y, max_drop):
    return standing(grid, x, z, from_y, max_drop)


def planner_route(grid, feet, goal):
    """Port of the observer route search: A* over the planner's own standing and passage rules."""
    import heapq
    start = standing(grid, feet[0], feet[2], feet[1] + 0.35)
    if start is None:
        return (False, 0, 0, 0)

    def key(p):
        return (math.floor(p[0]), round(p[1] * 16), math.floor(p[2]))

    dirs = [(0, 1), (1, 0), (0, -1), (-1, 0), (1, 1), (1, -1), (-1, 1), (-1, -1)]
    nodes = [(start, 0)]
    seen = {key(start): 0}
    heap = [(horizontal(start, goal) * 10, 0)]
    expanded = 0
    fail_standing = 0
    fail_passage = 0
    reached = False
    while heap and expanded < NAV_MAX_NODES:
        _, index = heapq.heappop(heap)
        if seen.get(key(nodes[index][0])) != index:
            continue
        point, cost = nodes[index]
        expanded += 1
        if horizontal(point, goal) < ARRIVAL_DISTANCE and abs(point[1] - goal[1]) < 0.15:
            reached = True
            break
        base = [math.floor(v) for v in point]
        for dx, dz in dirs:
            x, z = base[0] + dx, base[2] + dz
            if abs(x - math.floor(start[0])) > NAV_RADIUS or abs(z - math.floor(start[2])) > NAV_RADIUS:
                continue
            diagonal = dx != 0 and dz != 0
            nxt = standing_with_drop(grid, x + 0.5, z + 0.5, point[1], PLANNED_DROP)
            breaks = []
            if nxt is None:
                if diagonal:
                    fail_standing += 1
                    continue
                dug = dig_candidate(grid, point, dx, dz, PLANNED_DROP)
                if dug is None:
                    fail_standing += 1
                    continue
                nxt, breaks = dug
            jump = passage_with_drop(grid, point, nxt, PLANNED_DROP)
            if jump is None:
                fail_passage += 1
                continue
            if diagonal and diagonal_pit(grid, base, dx, dz, min(point[1], nxt[1])):
                fail_passage += 1
                continue
            k = key(nxt)
            step_cost = (14 if diagonal else 10) + (8 if jump else 0) + len(breaks) * 30
            if k in seen and nodes[seen[k]][1] <= cost + step_cost:
                continue
            priority = cost + step_cost + horizontal(nxt, goal) * 10
            seen[k] = len(nodes)
            nodes.append((nxt, cost + step_cost))
            heapq.heappush(heap, (priority, len(nodes) - 1))
    return (reached, expanded, fail_standing, fail_passage)


def constructed_near(grid, p, radius):
    for x in range(p[0] - radius, p[0] + radius + 1):
        for y in range(p[1] - 2, p[1] + 5):
            for z in range(p[2] - radius, p[2] + radius + 1):
                if is_constructed(grid.at([x, y, z])):
                    return True
    return False


def first_constructed(grid, p):
    for dy in range(-6, 13):
        radius = 3 if -2 <= dy <= 2 else 2
        for x in range(-radius, radius + 1):
            for z in range(-radius, radius + 1):
                if is_constructed(grid.at([p[0] + x, p[1] + dy, p[2] + z])):
                    return True
    return False


def block_center(grid, block):
    boxes = grid.boxes(([block[0] + 0.001, block[1] + 0.001, block[2] + 0.001],
                        [block[0] + 0.999, block[1] + 0.999, block[2] + 0.999]))
    if boxes:
        s = boxes[0][1]
        return [(s[i] + boxes[0][0][i]) * 0.5 for i in range(3)]
    return [block[0] + 0.5, block[1] + 0.5, block[2] + 0.5]


def ray(grid, eye, direction, distance):
    step = 0.02
    for i in range(1, int(distance / step) + 1):
        t = i * step
        p = [eye[0] + direction[0] * t, eye[1] + direction[1] * t, eye[2] + direction[2] * t]
        cell = [math.floor(v) for v in p]
        ident = grid.at(cell)
        if ident is None:
            return None
        if ident != "minecraft:air":
            return cell
    return None


def los(grid, pos, log, reach):
    eye = [pos[0], pos[1] + 1.62, pos[2]]
    aim = block_center(grid, log)
    d = [aim[i] - eye[i] for i in range(3)]
    dist = math.sqrt(sum(v * v for v in d))
    if dist > reach:
        return (False, "too_far", None)
    direction = [v / max(dist, 0.01) for v in d]
    hit = ray(grid, eye, direction, 6.0)
    if hit is None:
        return (False, "ray_failed", None)
    if hit == log:
        return (True, "exact", None)
    ident = grid.at(hit)
    if ident is not None and ident.endswith("_leaves") and abs(hit[0] - log[0]) <= 2 and abs(hit[2] - log[2]) <= 2:
        return (False, "leaf", hit)
    return (False, "hit_other", hit)


def horizontal(a, b):
    return math.hypot(a[0] - b[0], a[2] - b[2])


def tree_cells(grid, feet, radius):
    base = [math.floor(v) for v in feet]
    out = []
    for dy in range(-6, 7):
        for dx in range(-radius, radius + 1):
            for dz in range(-radius, radius + 1):
                cell = [base[0] + dx, base[1] + dy, base[2] + dz]
                if not is_log(grid.at(cell)):
                    continue
                if is_log(grid.at([cell[0], cell[1] - 1, cell[2]])):
                    continue
                out.append(cell)
    return out


def selection(record, reach=6.0, drop_limit=2.0, stand_near_tree=True, tree_anchored=False,
              stand_radius=4, require_route=False, costs_only=False):
    grid = Grid(record["neighbourhood"])
    feet = record["feet"]
    costs = route_costs(grid, feet)
    standing_cells = [(feet, 0.0)]
    for cell, cost in costs.items():
        if abs(cell[1] - feet[1]) <= 4.0:
            standing_cells.append(([cell[0] + 0.5, cell[1], cell[2] + 0.5], cost))
    trunks = [list(t) for t in record["trunks"]]
    trunks.sort(key=lambda a: horizontal(feet, [a[0] + 0.5, a[1], a[2] + 0.5]) + abs(a[1] - feet[1]) * 2.0)
    reasons = collections.Counter()
    guards = collections.Counter()
    for trunk in trunks:
        if constructed_near(grid, trunk, 3) or first_constructed(grid, trunk):
            guards["structure_guard"] += 1
            continue
        logs = []
        for dy in range(-1, 6):
            cell = [trunk[0], trunk[1] + dy, trunk[2]]
            if is_log(grid.at(cell)) and not constructed_near(grid, cell, 3):
                logs.append(cell)
        if not logs:
            guards["no_logs"] += 1
            continue
        best = None
        for pos, cost in standing_cells:
            for log in logs:
                exact, reason, hit = los(grid, pos, log, reach)
                reasons[reason] += 1
                if reason not in ("exact", "leaf"):
                    continue
                total = cost + horizontal(pos, [log[0] + 0.5, log[1], log[2] + 0.5]) * 0.1
                if best is None or total < best[0]:
                    best = (total, pos, log, exact)
        if best is None and stand_near_tree and not costs_only:
            offsets = [(1, 0), (-1, 0), (0, 1), (0, -1)] if not tree_anchored else [
                (dx, dz) for dx in range(-stand_radius, stand_radius + 1)
                for dz in range(-stand_radius, stand_radius + 1) if dx or dz]
            anchor_y = trunk[1] + 2.0 if tree_anchored else feet[1] + 2.0
            for dx, dz in offsets:
                x, z = trunk[0] + 0.5 + dx, trunk[2] + 0.5 + dz
                pos = standing(grid, x, z, anchor_y, drop_limit)
                if pos is None:
                    continue
                if tree_anchored:
                    if abs(pos[1] - trunk[1]) > 4.0 or horizontal(feet, pos) > 28.0:
                        continue
                elif abs(pos[1] - feet[1]) > 4.0 or horizontal(feet, pos) > 28.0:
                    continue
                standing_cells.append((pos, horizontal(feet, pos)))
                for log in logs:
                    exact, reason, hit = los(grid, pos, log, reach)
                    reasons[reason] += 1
                    if reason not in ("exact", "leaf"):
                        continue
                    total = horizontal(feet, pos)
                    if best is None or total < best[0]:
                        best = (total, pos, log, exact)
        if best is None and costs_only:
            for cell, cost in costs.items():
                if abs(cell[0] - trunk[0]) > stand_radius or abs(cell[2] - trunk[2]) > stand_radius or abs(cell[1] - trunk[1]) > 4:
                    continue
                pos = [cell[0] + 0.5, cell[1], cell[2] + 0.5]
                if horizontal(feet, pos) > 28.0:
                    continue
                for log in logs:
                    exact, reason, hit = los(grid, pos, log, reach)
                    reasons[reason] += 1
                    if reason not in ("exact", "leaf"):
                        continue
                    total = cost
                    if best is None or total < best[0]:
                        best = (total, pos, log, exact)
        if best is not None:
            if require_route:
                reached, expanded, fail_standing, fail_passage = planner_route(grid, feet, best[1])
                if reached:
                    return {"result": "ready_routable", "stand": best[1], "log": best[2],
                            "trunk": trunk, "costs": len(costs), "standing": len(standing_cells),
                            "reasons": dict(reasons), "guards": dict(guards),
                            "expanded": expanded, "fail_standing": fail_standing,
                            "fail_passage": fail_passage}
                reasons["no_route"] += 1
                continue
            return {"result": "ready", "stand": best[1], "log": best[2], "trunk": trunk,
                    "costs": len(costs), "standing": len(standing_cells), "reasons": dict(reasons),
                    "guards": dict(guards)}
    return {"result": "blocked", "costs": len(costs), "standing": len(standing_cells),
            "reasons": dict(reasons), "guards": dict(guards)}


def captured_selection(record, fix=False, require_route=False, costs_only=False):
    grid = Grid(record["neighbourhood"])
    feet = record["feet"]
    standing_cells = [(feet, 0.0)]
    seen = {tuple(feet)}
    for r in record["rejections"]:
        p = tuple(r["stand"])
        if p not in seen:
            seen.add(p)
            standing_cells.append((list(p), horizontal(feet, list(p))))
    trunks = [list(t) for t in record["trunks"]]
    trunks.sort(key=lambda a: horizontal(feet, [a[0] + 0.5, a[1], a[2] + 0.5]) + abs(a[1] - feet[1]) * 2.0)
    reasons = collections.Counter()
    for trunk in trunks:
        if any(t == trunk and k == "structure_guard" for t, k in record["guard_skips"]):
            continue
        if constructed_near(grid, trunk, 3) or first_constructed(grid, trunk):
            continue
        logs = []
        for dy in range(-1, 6):
            cell = [trunk[0], trunk[1] + dy, trunk[2]]
            if is_log(grid.at(cell)) and not constructed_near(grid, cell, 3):
                logs.append(cell)
        if not logs:
            continue
        best = None
        candidates = list(standing_cells)
        if costs_only:
            for cell, cost in route_costs(grid, feet).items():
                if abs(cell[0] - trunk[0]) > 4 or abs(cell[2] - trunk[2]) > 4 or abs(cell[1] - trunk[1]) > 4:
                    continue
                candidates.append(([cell[0] + 0.5, cell[1], cell[2] + 0.5], cost))
        if fix and not costs_only:
            for dx in range(-4, 5):
                for dz in range(-4, 5):
                    if not dx and not dz:
                        continue
                    x, z = trunk[0] + 0.5 + dx, trunk[2] + 0.5 + dz
                    pos = standing(grid, x, z, trunk[1] + 2.0)
                    if pos is None or abs(pos[1] - trunk[1]) > 4.0 or horizontal(feet, pos) > 28.0:
                        continue
                    candidates.append((pos, horizontal(feet, pos)))
        for pos, cost in candidates:
            for log in logs:
                exact, reason, hit = los(grid, pos, log, 4.5)
                reasons[reason] += 1
                if reason not in ("exact", "leaf"):
                    continue
                total = cost + horizontal(pos, [log[0] + 0.5, log[1], log[2] + 0.5]) * 0.1
                if best is None or total < best[0]:
                    best = (total, pos, log, exact)
        if best is not None:
            if require_route:
                reached, expanded, fail_standing, fail_passage = planner_route(grid, feet, best[1])
                if reached:
                    return {"result": "ready_routable", "stand": best[1], "log": best[2],
                            "trunk": trunk, "costs": record["route_costs"],
                            "standing": len(standing_cells), "reasons": dict(reasons), "guards": {},
                            "expanded": expanded, "fail_standing": fail_standing,
                            "fail_passage": fail_passage}
                reasons["no_route"] += 1
                continue
            return {"result": "ready", "stand": best[1], "log": best[2], "trunk": trunk,
                    "costs": record["route_costs"], "standing": len(standing_cells),
                    "reasons": dict(reasons), "guards": {}}
    return {"result": "blocked", "costs": record["route_costs"], "standing": len(standing_cells),
            "reasons": dict(reasons), "guards": {}}


def trip_selection(record):
    """Port of the new gather_wood trip logic on one captured neighbourhood."""
    r = captured_selection(record, require_route=True, costs_only=True)
    if r["result"] == "ready_routable":
        return r
    grid = Grid(record["neighbourhood"])
    feet = record["feet"]
    far = []
    for t in record["trunks"]:
        if constructed_near(grid, list(t), 3) or first_constructed(grid, list(t)):
            continue
        d = horizontal(feet, [t[0] + 0.5, t[1], t[2] + 0.5])
        if d > NAV_RADIUS:
            far.append((d, [t[0] + 0.5, t[1], t[2] + 0.5]))
    far.sort()
    goal = far[0][1] if far else None
    if goal is None:
        base = [math.floor(v) for v in feet]
        candidates = []
        for distance in (8, 10, 12):
            for dx, dz in [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)]:
                x, z = base[0] + dx * distance, base[2] + dz * distance
                for y in range(base[1] + 4, base[1] - 5, -1):
                    support = grid.at([x, y - 1, z])
                    cell = [x, y, z]
                    if not natural_solid(support) or first_constructed(grid, cell):
                        continue
                    pos = standing(grid, x + 0.5, z + 0.5, y + 0.35, PLANNED_DROP)
                    if pos is None or abs(pos[1] - y) > 1.1:
                        continue
                    constructed = sum(
                        1 for cx in range(x - 3, x + 4) for cy in range(y - 2, y + 5)
                        for cz in range(z - 3, z + 4)
                        if is_constructed(grid.at([cx, cy, cz])))
                    candidates.append((constructed, -horizontal(feet, pos), pos))
        candidates.sort()
        goal = candidates[0][2] if candidates else None
    r["far_goal"] = goal
    if goal is None:
        return r
    dx, dz = goal[0] - feet[0], goal[2] - feet[2]
    distance = math.hypot(dx, dz) or 0.1
    for fraction in (1.0, 0.75, 0.5, 0.25):
        length = min(14.0, distance) * fraction
        x = math.floor(feet[0] + dx / distance * length)
        z = math.floor(feet[2] + dz / distance * length)
        for y in range(math.floor(feet[1]) + 3, math.floor(feet[1]) - 4, -1):
            pos = standing(grid, x + 0.5, z + 0.5, y + 0.35, PLANNED_DROP)
            if pos is None or abs(pos[1] - y) > 1.1:
                continue
            reached, expanded, fail_standing, fail_passage = planner_route(grid, feet, pos)
            r["leg"] = pos
            r["expanded"] = expanded
            r["fail_standing"] = fail_standing
            r["fail_passage"] = fail_passage
            if reached:
                r["result"] = "trip_routable"
                return r
    return r


def exploration_goal(grid, feet, exempt_constructed=True):
    """Port of menu::exploration_goal: an 8-block leg on natural ground."""
    base = [math.floor(v) for v in feet]
    for dx, dz in [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (-1, -1), (1, -1), (-1, 1)]:
        p = [base[0] + dx * 8, base[1], base[2] + dz * 8]
        if not natural_solid(grid.at([p[0], p[1] - 1, p[2]])):
            continue
        if exempt_constructed and first_constructed(grid, p):
            continue
        return [p[0] + 0.5, p[1], p[2] + 0.5]
    return None


def surface_exit_cell(grid, feet):
    """Port of the escape-dig step: nearest verified natural-ground surface."""
    base = [math.floor(v) for v in feet]
    best = None
    for dx in range(-3, 4):
        for dz in range(-3, 4):
            for y in range(base[1] - 6, base[1] + 5):
                cell = [base[0] + dx, y, base[2] + dz]
                support = grid.at([cell[0], y - 1, cell[2]])
                if not natural_solid(support) or first_constructed(grid, cell):
                    continue
                pos = standing(grid, cell[0] + 0.5, cell[2] + 0.5, y + 0.35, PLANNED_DROP)
                if pos is None or abs(pos[1] - y) > 1.1:
                    continue
                reached, _, _, _ = planner_route(grid, feet, pos)
                if reached:
                    d = horizontal(feet, pos)
                    if best is None or d < best[0]:
                        best = (d, pos)
    return best[1] if best else None


def stage_check(record, fixed):
    """Replay the trip and explore stages of the wood trip on one capture."""
    grid = Grid(record["neighbourhood"])
    feet = record["feet"]
    r = trip_selection(record)
    legs = 0
    if r["result"] == "trip_routable" and r.get("far_goal") and r.get("leg"):
        goal = r["far_goal"]
        pos = r["leg"]
        legs = 1
        for _ in range(3):
            if horizontal(pos, goal) <= 2.0:
                break
            dx, dz = goal[0] - pos[0], goal[2] - pos[2]
            distance = math.hypot(dx, dz) or 0.1
            nxt = None
            for fraction in (1.0, 0.75, 0.5, 0.25):
                length = min(14.0, distance) * fraction
                x, z = math.floor(pos[0] + dx / distance * length), math.floor(pos[2] + dz / distance * length)
                for y in range(math.floor(pos[1]) + 3, math.floor(pos[1]) - 4, -1):
                    cand = standing(grid, x + 0.5, z + 0.5, y + 0.35, PLANNED_DROP)
                    if cand is None or abs(cand[1] - y) > 1.1:
                        continue
                    reached, _, _, _ = planner_route(grid, pos, cand)
                    if reached and (not fixed or horizontal(pos, cand) > 2.0):
                        nxt = cand
                        break
                if nxt:
                    break
            if nxt is None:
                break
            pos = nxt
            legs += 1
    explore_goal = exploration_goal(grid, feet)
    exit_cell = None
    explore_after_exit = None
    if explore_goal is None and fixed:
        exit_cell = surface_exit_cell(grid, feet)
        if exit_cell:
            explore_after_exit = exploration_goal(grid, exit_cell)
    return {
        "trip_routable": r["result"] == "trip_routable",
        "legs": legs,
        "explore_goal": explore_goal is not None,
        "exit_cell": exit_cell,
        "explore_after_exit": explore_after_exit,
    }



def home_check(record):
    """Port of the home adoption and non-destructive exit rules on one capture."""
    grid = Grid(record["neighbourhood"])
    feet = record["feet"]
    base = [math.floor(v) for v in feet]
    built = 0
    for y in range(base[1]-2, base[1]+5):
        for x in range(base[0]-8, base[0]+9):
            for z in range(base[2]-8, base[2]+9):
                if is_constructed(grid.at([x,y,z])): built += 1
    interior = None
    for y in range(base[1]-2, base[1]+3):
        for x in range(base[0]-6, base[0]+7):
            for z in range(base[2]-6, base[2]+7):
                cell=[x,y,z]
                if grid.at(cell)!="minecraft:air" or grid.at([x,y+1,z])!="minecraft:air": continue
                walls=sum(1 for dx in range(-2,3) for dz in range(-2,3) if (dx or dz) and (is_constructed(grid.at([x+dx,y,z+dz])) or is_constructed(grid.at([x+dx,y+1,z+dz]))))
                if walls>=3:
                    d=horizontal(feet,[x+.5,y,z+.5])
                    if interior is None or d<interior[0]: interior=(d,[x+.5,y,z+.5])
    # BFS over non-destructive cells (air or water), 32-block radius, unguarded natural ground target
    import collections as C
    start=(base[0],base[1],base[2])
    q=C.deque([start]); seen={start}; exit_cell=None; steps=0
    while q and steps<4000:
        p=q.popleft(); steps+=1
        x,y,z=p
        if abs(x-base[0])>32 or abs(z-base[2])>32: continue
        support=grid.at([x,y-1,z])
        near_built=any(is_constructed(grid.at([x+dx,y,z+dz])) for dx in range(-2,3) for dz in range(-2,3))
        if natural_solid(support) and not near_built and grid.at(p)=="minecraft:air":
            exit_cell=[x+.5,y,z+.5]; break
        for dx,dy,dz in [(1,0,0),(-1,0,0),(0,0,1),(0,0,-1),(0,1,0),(0,-1,0)]:
            n=(x+dx,y+dy,z+dz)
            if n in seen: continue
            ident=grid.at(n)
            if ident not in ("minecraft:air","minecraft:water","minecraft:flowing_water"): continue
            seen.add(n); q.append(n)
    return {"built":built,"home_cell":interior[1] if interior else None,"exit":exit_cell,"expanded":steps}

def last8_check(record):
    """Replay the picker final-leg injection on one real capture: a decoded
    stand within 16 blocks plus a guard-0 log with line of sight. Also report
    whether the navigator's exact standing/passage rules can WALK to that
    stand, which is the live "no walkable route found" check."""
    grid = Grid.from_capture(record["neighbourhood"])
    feet = record["feet"]
    for trunk, stand in (([-101, 65, -21], [-100.5, 62.0, -22.5]),
                         ([-85, 66, 14], [-84.5, 62.0, 11.5])):
        if horizontal(feet, stand) > 16.:
            continue
        for dy in range(-1, 6):
            log = [trunk[0], trunk[1] + dy, trunk[2]]
            ident = grid.at(log)
            if not ident or not ident.endswith("_log") or "stripped" in ident:
                continue
            built = any(
                is_constructed(grid.at([log[0] + dx, log[1] + ddy, log[2] + dz]))
                for dx in range(-3, 4) for dz in range(-3, 4) for ddy in range(-2, 5)
            )
            if built:
                continue
            _, reason, _ = los(grid, stand, log, 4.5)
            if reason in ("exact", "leaf"):
                return {"stand": stand, "log": log, "reason": reason,
                        "route_reachable": planner_route(grid, feet, stand)[0]}
    return None


def stair_check(record, stand):
    """Whether a guard-0 natural-ground staircase can climb toward `stand`:
    successive one-block rising cells whose material is clearable (natural
    solid or leaves) and whose neighbours hold no constructed blocks."""
    grid = Grid.from_capture(record["neighbourhood"])
    feet = record["feet"]
    base = [math.floor(v) for v in feet]
    dx = 1 if stand[0] > feet[0] else -1
    dz = 1 if stand[2] > feet[2] else -1
    steps = 0
    x, y, z = base
    for _ in range(12):
        cell = [x + dx, y, z + dz]
        ident = grid.at(cell)
        guard0 = not any(
            is_constructed(grid.at([cell[0] + a, cell[1] + b, cell[2] + c]))
            for a in range(-2, 3) for c in range(-2, 3) for b in range(-2, 5)
        )
        if ident and natural_solid(ident) and guard0:
            steps += 1
        x, z = x + dx, z + dz
        if y < stand[1]:
            y += 1
        if horizontal([x + 0.5, y, z + 0.5], stand) <= 2.:
            return {"steps": steps, "reached": True}
    return {"steps": steps, "reached": False}

def crater_routes(path):
    """Replay the Antigravity mapping's verified crater routes against the
    same navigator rules: 6-block south drop, leg caps, zero digs, exact LOS."""
    with open(path) as f:
        data = json.load(f)
    rules = data["rules"]
    drop = data["house"]["lowest_non_destructive_drop_to_crater"]
    assert drop["drop_blocks"] == 6 and drop["placed_blocks_broken"] == 0
    print("south_drop", drop["from"], "->", drop["to"], "blocks", drop["drop_blocks"])
    ok = 0
    for tree in data["ranked_walkable_trees"]:
        stand = tree["recommended_stand"]
        log = tree["recommended_target_log"]
        best = None
        for route in tree["routes"]:
            wp = route["leg_waypoints"]
            legs_ok = all(
                horizontal(a, b) <= rules["leg_horizontal_cap_m"] + 0.01
                for a, b in zip(wp, wp[1:])
            )
            if legs_ok and route["digs"] == 0 and route["goal_stand"] == stand:
                best = route
                break
        print(tree["id"], "stand", stand, "log", log,
              "los", tree["recommended_los_reason"],
              tree["recommended_los_distance_m"],
              "route", best["route_id"] if best else None,
              "legs", best["leg_count"] if best else 0,
              "strict", best["strict_replay_verified"] if best else False)
        if best and tree["recommended_los_reason"] == "exact":
            ok += 1
    print("walkable_trees_ready", ok, "/", len(data["ranked_walkable_trees"]))



def southledge_check(captures):
    """Replay the south-ledge leg on real captures: the ledge is a planned
    goal, while one step past the edge and the 6-block landing are a fall."""
    ledge = [-104.5, 62.0, 6.5]
    edge = [-104.5, 62.0, 7.5]
    landing = [-104.5, 56.0, 7.5]
    checked = 0
    for c in captures:
        g = Grid.from_capture(c["neighbourhood"])
        f = c["feet"]
        if horizontal(f, ledge) >= 6.:
            continue
        checked += 1
        print("feet", [round(v, 1) for v in f],
              "ledge", planner_route(g, f, ledge)[0],
              "edge_step", planner_route(g, f, edge)[0],
              "landing", planner_route(g, f, landing)[0])
    print("near_ledge_captures", checked)


def main():
    captures = []
    for line in open(sys.argv[1]):
        outer = json.loads(line)
        payload = outer["line"].split("picker_capture: ", 1)[1]
        captures.append(json.loads(payload))
    mode = sys.argv[2] if len(sys.argv) > 2 else "check"
    if mode == "crater":
        crater_routes(sys.argv[3])
        return
    if mode == "southledge":
        southledge_check(captures)
        return
    if mode == "before":
        results = [captured_selection(c, fix=True, require_route=True) for c in captures]
    elif mode == "after":
        results = [captured_selection(c, require_route=True, costs_only=True) for c in captures]
    elif mode == "check":
        results = [selection(c) for c in captures]
    elif mode == "fix":
        results = [selection(c, reach=4.5, drop_limit=2.0, tree_anchored=True, stand_radius=4)
                   for c in captures]
    elif mode == "home":
        hs = [home_check(c) for c in captures]
        print(f"mode={mode} captures={len(captures)}")
        print("built_structures", sum(h["built"] >= 12 for h in hs))
        print("home_cells", sum(h["home_cell"] is not None for h in hs))
        print("exits", sum(h["exit"] is not None for h in hs))
        print("placed_blocks_needed", 0)
        return
    elif mode == "last8":
        results = [last8_check(c) for c in captures]
        print(f"mode={mode} captures={len(captures)} los_ready={sum(r is not None for r in results)}")
        print("route_reachable", sum(r is not None and r["route_reachable"] for r in results))
        print("trees", collections.Counter(tuple(r["log"][::2]) if r else None for r in results))
        return
    elif mode == "stair":
        for name, stand in (("t7", [-117.5, 66.0, -9.5]), ("t9", [-100.5, 62.0, -22.5])):
            res = [stair_check(c, stand) for c in captures]
            print(name, "stair_steps", collections.Counter(r["steps"] for r in res),
                  "reached", sum(r["reached"] for r in res), "/", len(res))
        return
    elif mode in ("stage-before", "stage-after"):
        fixed = mode == "stage-after"
        stages = [stage_check(c, fixed) for c in captures]
        print(f"mode={mode} captures={len(captures)}")
        print("trip_routable", sum(s["trip_routable"] for s in stages))
        print("leg_counts", collections.Counter(s["legs"] for s in stages))
        print("explore_goal_now", sum(s["explore_goal"] for s in stages))
        print("surface_exit_cells", sum(s["exit_cell"] is not None for s in stages))
        print("explore_goal_after_exit", sum(s["explore_after_exit"] is not None for s in stages))
        return
    elif mode == "trip":
        results = [trip_selection(c) for c in captures]
    elif mode == "captured":
        results = [captured_selection(c) for c in captures]
    elif mode == "captured-fix":
        results = [captured_selection(c, fix=True) for c in captures]
    else:
        raise SystemExit(f"unknown mode {mode}")
    ready = sum(r["result"] == "ready" for r in results)
    routable = sum(r["result"] == "ready_routable" for r in results)
    trip = sum(r["result"] == "trip_routable" for r in results)
    print(f"mode={mode} captures={len(captures)} ready={ready} ready_routable={routable} trip_routable={trip} blocked={len(results) - ready - routable - trip}")
    print("route_cost_sizes", collections.Counter(r["costs"] for r in results))
    print("standing_sizes", collections.Counter(r["standing"] for r in results))
    print("reasons", collections.Counter({k: sum(r["reasons"].get(k, 0) for r in results) for k in
                                          set(k for r in results for k in r["reasons"])}))
    print("guards", collections.Counter({k: sum(r["guards"].get(k, 0) for r in results) for k in
                                         set(k for r in results for k in r["guards"])}))
    for c, r in zip(captures, results):
        print(c["attempt"], c["feet"], r["result"], r.get("stand"), r.get("log"))


if __name__ == "__main__":
    main()


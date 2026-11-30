import { describe, expect, it } from "vitest";
import { sortIsoSceneItems } from "./officeSceneRenderer";
import { DOORWAYS, FURNITURE, MEETING_SEATS, OFFICE_REGIONS, REST_SEATS, STUDIO_ROOM, WORK_SEATS } from "./studioMap";

const walkable = (col: number, row: number) => STUDIO_ROOM.tiles[row * STUDIO_ROOM.cols + col] === 1;

describe("等轴测开放式工作室沙盘地图", () => {
  it("五个功能区互不重叠，全部落在 32×32 的地板范围内", () => {
    expect([STUDIO_ROOM.cols, STUDIO_ROOM.rows, STUDIO_ROOM.cellSize]).toEqual([32, 32, 16]);
    expect(OFFICE_REGIONS.map((region) => region.name)).toEqual([
      "主控门厅",
      "协作工位",
      "研讨圆桌",
      "咖啡图书角",
      "露台花园",
    ]);
    for (const region of OFFICE_REGIONS) {
      expect(region.col).toBeGreaterThan(0);
      expect(region.row).toBeGreaterThan(0);
      expect(region.col + region.cols).toBeLessThanOrEqual(32);
      expect(region.row + region.rows).toBeLessThanOrEqual(32);
      for (const other of OFFICE_REGIONS) {
        if (region.id === other.id) continue;
        const overlap =
          region.col < other.col + other.cols &&
          region.col + region.cols > other.col &&
          region.row < other.row + other.rows &&
          region.row + region.rows > other.row;
        expect(overlap).toBe(false);
      }
    }
  });

  it("组长主台与协作岛共八个独立工位，研讨圆桌与休闲露台各有八座且均可站立", () => {
    const inside = (cell: { col: number; row: number }, ids: string[]) =>
      OFFICE_REGIONS.some(
        (region) =>
          ids.includes(region.id) &&
          cell.col > region.col &&
          cell.col < region.col + region.cols - 1 &&
          cell.row > region.row &&
          cell.row < region.row + region.rows - 1,
      );

    expect(inside(WORK_SEATS[0], ["command"])).toBe(true);
    for (const seat of WORK_SEATS.slice(1)) {
      expect(inside(seat, ["pods"])).toBe(true);
    }

    for (const [seats, ids] of [
      [WORK_SEATS, ["command", "pods"]],
      [MEETING_SEATS, ["hub"]],
      [REST_SEATS, ["cafe", "terrace"]],
    ] as const) {
      expect(seats).toHaveLength(8);
      expect(new Set(seats.map((seat) => `${seat.col},${seat.row}`)).size).toBe(8);
      for (const seat of seats) {
        expect(walkable(seat.col, seat.row)).toBe(true);
        expect(inside(seat, [...ids])).toBe(true);
      }
    }
  });

  it("外沿隔断与立体家具阻挡行走，开放式门廊保持通行", () => {
    for (const furniture of FURNITURE) {
      for (let row = furniture.row; row < furniture.row + furniture.rows; row += 1) {
        for (let col = furniture.col; col < furniture.col + furniture.cols; col += 1) {
          expect(walkable(col, row)).toBe(false);
        }
      }
    }
    expect(walkable(1, 1)).toBe(false);
    expect(walkable(0, 0)).toBe(false);
    for (const door of DOORWAYS) expect(walkable(door.col, door.row)).toBe(true);
  });

  it("从中央门廊可达全部二十四个座位与五个功能区", () => {
    const reached = new Set<string>();
    const queue = [{ col: 7, row: 15 }];
    for (let i = 0; i < queue.length; i += 1) {
      const cell = queue[i];
      const key = `${cell.col},${cell.row}`;
      if (reached.has(key) || !walkable(cell.col, cell.row)) continue;
      reached.add(key);
      for (const [dx, dy] of [[1, 0], [-1, 0], [0, 1], [0, -1]]) {
        const col = cell.col + dx;
        const row = cell.row + dy;
        if (col >= 0 && row >= 0 && col < 32 && row < 32) queue.push({ col, row });
      }
    }
    for (const seat of [...WORK_SEATS, ...MEETING_SEATS, ...REST_SEATS]) {
      expect(reached.has(`${seat.col},${seat.row}`)).toBe(true);
    }
    for (const region of OFFICE_REGIONS) {
      expect(
        [...reached].some((key) => {
          const [col, row] = key.split(",").map(Number);
          return (
            col > region.col &&
            col < region.col + region.cols - 1 &&
            row > region.row &&
            row < region.row + region.rows - 1
          );
        }),
      ).toBe(true);
    }
  });

  it("等轴测包围盒拓扑排序保证南侧长岛北侧 8 号位成员先画于桌后，南侧角色后画于桌前", () => {
    const southIsland = FURNITURE.find((item) => item.kind === "deskIsland" && item.cols === 8);
    expect(southIsland).toBeDefined();
    const desk = southIsland!;
    const seat7 = WORK_SEATS[7];
    const seat6 = WORK_SEATS[6];

    const sorted = sortIsoSceneItems([
      {
        id: "desk",
        minCol: desk.col,
        maxCol: desk.col + desk.cols,
        minRow: desk.row,
        maxRow: desk.row + desk.rows,
        depth: desk.col + desk.cols * 0.55 + desk.row + desk.rows * 0.55,
      },
      {
        id: "actor-seat7-north",
        minCol: seat7.col + 0.2,
        maxCol: seat7.col + 0.8,
        minRow: seat7.row + 0.2,
        maxRow: seat7.row + 0.8,
        depth: seat7.col + 0.5 + seat7.row + 0.5 + 0.12,
      },
      {
        id: "actor-south-west",
        minCol: 6.2,
        maxCol: 6.8,
        minRow: 27.2,
        maxRow: 27.8,
        depth: 6.5 + 27.5 + 0.12,
      },
      {
        id: "actor-seat6-south",
        minCol: seat6.col + 0.2,
        maxCol: seat6.col + 0.8,
        minRow: seat6.row + 0.2,
        maxRow: seat6.row + 0.8,
        depth: seat6.col + 0.5 + seat6.row + 0.5 + 0.12,
      },
    ]);

    const order = sorted.map((item) => item.id);
    expect(order.indexOf("actor-seat7-north")).toBeLessThan(order.indexOf("desk"));
    expect(order.indexOf("desk")).toBeLessThan(order.indexOf("actor-south-west"));
    expect(order.indexOf("desk")).toBeLessThan(order.indexOf("actor-seat6-south"));
  });
});

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { cn } from "@/lib/utils";

const VIRTUALIZE_THRESHOLD = 48;
const MIN_COL_WIDTH = 300;
const MAX_COL_WIDTH = 350;
const GRID_GAP = 14;
const ESTIMATED_ROW_HEIGHT = 256;
const OVERSCAN_ROWS = 3;

export interface VirtualGridWindow {
  columns: number;
  columnWidth: number;
  startRow: number;
  endRow: number;
  startIndex: number;
  endIndex: number;
  paddingTop: number;
  paddingBottom: number;
}

export function computeVirtualGridWindow(params: {
  totalItems: number;
  containerWidth: number;
  viewportHeight: number;
  scrollTop: number;
  gridOffsetTop: number;
  rowHeight: number;
}): VirtualGridWindow {
  const rowHeight = Math.max(120, params.rowHeight);
  const columns = Math.max(1, Math.floor((params.containerWidth + GRID_GAP) / (MIN_COL_WIDTH + GRID_GAP)));
  const columnWidth = Math.max(
    1,
    Math.min(MAX_COL_WIDTH, Math.floor((params.containerWidth - GRID_GAP * (columns - 1)) / columns))
  );
  const totalRows = Math.ceil(params.totalItems / columns);
  if (totalRows === 0) {
    return { columns, columnWidth, startRow: 0, endRow: -1, startIndex: 0, endIndex: 0, paddingTop: 0, paddingBottom: 0 };
  }

  const stride = rowHeight + GRID_GAP;
  const contentHeight = Math.max(0, totalRows * stride - GRID_GAP);
  const maxRelScrollTop = Math.max(0, contentHeight - params.viewportHeight);
  // 列表因筛选/切换缩小时将相对滚动位置钳制到新内容高度内，防止 startRow > endRow 出现空白页与虚高 paddingTop
  const relScrollTop = Math.min(maxRelScrollTop, Math.max(0, params.scrollTop - params.gridOffsetTop));
  const endRow = Math.min(totalRows - 1, Math.ceil((relScrollTop + params.viewportHeight) / stride) + OVERSCAN_ROWS);
  const startRow = Math.min(endRow, Math.max(0, Math.floor(relScrollTop / stride) - OVERSCAN_ROWS));

  return {
    columns,
    columnWidth,
    startRow,
    endRow,
    startIndex: startRow * columns,
    endIndex: Math.min(params.totalItems, (endRow + 1) * columns),
    paddingTop: startRow * stride,
    paddingBottom: Math.max(0, (totalRows - 1 - endRow) * stride),
  };
}

interface VirtualizedWindowGridProps<T extends { id: string }> {
  items: readonly T[];
  scrollContainerRef: React.RefObject<HTMLDivElement | null>;
  renderItem: (item: T) => React.ReactNode;
  className?: string;
}

/**
 * 复用页面唯一 PageBody 滚动容器的自适应虚拟化卡片网格：
 * - 条目 <= 48 或测试环境无真实视口尺寸时直接走原生 CSS Grid；
 * - 大列表仅挂载可视区 + 上下 3 行 overscan，同行内滚动零重渲染，且不会因行高/数量变化反复重建 Observer。
 */
export function VirtualizedWindowGrid<T extends { id: string }>({
  items,
  scrollContainerRef,
  renderItem,
  className,
}: VirtualizedWindowGridProps<T>) {
  const wrapperRef = useRef<HTMLDivElement | null>(null);
  const gridRef = useRef<HTMLDivElement | null>(null);
  const rowHeightRef = useRef(ESTIMATED_ROW_HEIGHT);
  const totalItemsRef = useRef(items.length);
  totalItemsRef.current = items.length;

  const shouldMeasure = items.length > VIRTUALIZE_THRESHOLD;
  const [windowState, setWindowState] = useState<VirtualGridWindow | null>(null);
  const [unmeasurable, setUnmeasurable] = useState(false);

  const recompute = useCallback(() => {
    const container = scrollContainerRef.current;
    const wrapper = wrapperRef.current;
    if (!container || !wrapper || totalItemsRef.current <= VIRTUALIZE_THRESHOLD) {
      setWindowState((prev) => (prev === null ? prev : null));
      setUnmeasurable(false);
      return;
    }
    const containerWidth = Math.round(wrapper.clientWidth);
    const viewportHeight = Math.round(container.clientHeight);
    if (containerWidth <= 0 || viewportHeight <= 0) {
      setWindowState((prev) => (prev === null ? prev : null));
      setUnmeasurable(true);
      return;
    }
    setUnmeasurable(false);
    const containerRect = container.getBoundingClientRect();
    const wrapperRect = wrapper.getBoundingClientRect();
    const gridOffsetTop = Math.max(0, Math.round(wrapperRect.top - containerRect.top + container.scrollTop));
    const next = computeVirtualGridWindow({
      totalItems: totalItemsRef.current,
      containerWidth,
      viewportHeight,
      scrollTop: container.scrollTop,
      gridOffsetTop,
      rowHeight: rowHeightRef.current,
    });
    setWindowState((prev) =>
      prev !== null &&
      prev.columns === next.columns &&
      prev.columnWidth === next.columnWidth &&
      prev.startIndex === next.startIndex &&
      prev.endIndex === next.endIndex &&
      prev.paddingTop === next.paddingTop &&
      prev.paddingBottom === next.paddingBottom
        ? prev
        : next
    );
  }, [scrollContainerRef]);

  useEffect(() => {
    if (!shouldMeasure) {
      setWindowState(null);
      setUnmeasurable(false);
      return;
    }
    const container = scrollContainerRef.current;
    const wrapper = wrapperRef.current;
    if (!container || !wrapper) return;

    let rafId = 0;
    const schedule = () => {
      if (rafId !== 0) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = 0;
        recompute();
      });
    };

    recompute();
    container.addEventListener("scroll", schedule, { passive: true });
    let resizeObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      resizeObserver = new ResizeObserver(schedule);
      resizeObserver.observe(container);
      resizeObserver.observe(wrapper);
    }

    return () => {
      container.removeEventListener("scroll", schedule);
      resizeObserver?.disconnect();
      if (rafId !== 0) window.cancelAnimationFrame(rafId);
    };
  }, [shouldMeasure, scrollContainerRef, recompute]);

  // 条目数量变化时直接刷新切片，无需重建 ResizeObserver
  useLayoutEffect(() => {
    if (shouldMeasure) {
      recompute();
    } else {
      setWindowState((prev) => (prev === null ? prev : null));
      setUnmeasurable(false);
    }
  }, [shouldMeasure, items.length, recompute]);

  // 首行渲染后测量真实行高，仅行高变化超过 2px 时更新切片高度
  useLayoutEffect(() => {
    if (!shouldMeasure || !windowState) return;
    const firstCard = gridRef.current?.firstElementChild as HTMLElement | null;
    if (!firstCard) return;
    const measured = Math.round(firstCard.getBoundingClientRect().height);
    if (measured >= 120 && Math.abs(measured - rowHeightRef.current) > 2) {
      rowHeightRef.current = measured;
      recompute();
    }
  }, [shouldMeasure, windowState, recompute]);

  // 超过阈值且尚未完成首次视口测量时，仅挂载空测量容器，避免首帧全量挂载所有卡片
  if (shouldMeasure && !windowState && !unmeasurable) {
    return <div ref={wrapperRef} className={className} />;
  }

  if (!shouldMeasure || !windowState) {
    return (
      <div
        ref={wrapperRef}
        className={cn(
          "grid grid-cols-[repeat(auto-fill,minmax(min(300px,100%),350px))] items-stretch justify-start gap-3.5",
          className
        )}
      >
        {items.map(renderItem)}
      </div>
    );
  }

  return (
    <div ref={wrapperRef} style={{ paddingTop: windowState.paddingTop, paddingBottom: windowState.paddingBottom }}>
      <div
        ref={gridRef}
        className={cn("grid items-stretch justify-start", className)}
        style={{
          gridTemplateColumns: `repeat(${windowState.columns}, ${windowState.columnWidth}px)`,
          gap: `${GRID_GAP}px`,
        }}
      >
        {items.slice(windowState.startIndex, windowState.endIndex).map(renderItem)}
      </div>
    </div>
  );
}

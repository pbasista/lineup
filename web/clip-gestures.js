import { useLayoutEffect, useRef } from './vendor/preact-htm.module.js';

export const clipAction = 'a, button:not(.clip-select), input, label, .clip-stream-editor';

export function useClipMarquee({ active, visible, selection, mode, editing, commit }) {
  const box = useRef(null);
  const gesture = useRef(null);
  const suppressClick = useRef(false);
  // Dragstart can target the draggable row even when pointerdown hit a button.
  const actionPress = useRef(false);

  function start(event) {
    finish();
    actionPress.current = Boolean(event.target.closest(clipAction));
    suppressClick.current = false;
    const area = event.currentTarget;
    if (event.pointerType !== 'mouse' || event.button !== 0 || !visible.length || editing ||
      actionPress.current || event.target.closest('.import-progress') ||
      (!mode && event.target.closest('.clip-text, .clip-art'))) return;
    const bounds = area.getBoundingClientRect();
    const x = event.clientX - bounds.left;
    if (x < 0 || x >= area.clientWidth || event.clientY - bounds.top >= area.clientHeight) return;
    const y = event.clientY - bounds.top + area.scrollTop;
    gesture.current = { area, pointer: event.pointerId, x, y, downX: event.clientX, downY: event.clientY,
      toggle: event.ctrlKey || event.metaKey, add: event.shiftKey, previous: selection, drawn: new Set(), frame: 0 };
    event.preventDefault();
    // Capture only after crossing the threshold, so a plain click still targets its row.
  }

  function move(event) {
    const operation = gesture.current;
    if (!operation || operation.pointer !== event.pointerId) return;
    if (!(event.buttons & 1)) {
      finish(event);
      return;
    }
    if (!operation.rows) {
      if (Math.hypot(event.clientX - operation.downX, event.clientY - operation.downY) < 4) return;
      const { area } = operation;
      const bounds = area.getBoundingClientRect();
      const scrollTop = area.scrollTop;
      operation.rows = Array.from(area.querySelectorAll('.clip-row'), (row) => {
        const rect = row.getBoundingClientRect();
        const top = rect.top - bounds.top + scrollTop;
        return { row, key: row.dataset.clipKey, top, bottom: top + rect.height,
          left: rect.left - bounds.left, right: rect.right - bounds.left };
      });
      area.setPointerCapture(event.pointerId);
      area.focus({ preventScroll: true });
      area.classList.add('clips-marquee-active');
    }
    operation.pointerX = event.clientX;
    operation.pointerY = event.clientY;
    if (!operation.frame) operation.frame = requestAnimationFrame(drawFrame);
  }

  function drawFrame() { draw(gesture.current, true); }
  function draw(operation, autoscroll) {
    const { area, previous, drawn, toggle, add } = operation;
    operation.frame = 0;
    const bounds = area.getBoundingClientRect();
    const height = area.clientHeight;
    const width = area.clientWidth;
    const y = operation.pointerY - bounds.top;
    const oldScroll = area.scrollTop;
    if (autoscroll) {
      const edge = Math.min(42, height / 3);
      const delta = y < edge ? -Math.ceil(Math.min(32, (edge - y) / 2))
        : y > height - edge ? Math.ceil(Math.min(32, (y - height + edge) / 2)) : 0;
      if (delta) area.scrollTop = oldScroll + delta;
    }
    const scrollTop = area.scrollTop;
    const x = Math.max(0, Math.min(width, operation.pointerX - bounds.left));
    const endY = Math.max(0, Math.min(height, y)) + scrollTop;
    const left = Math.min(x, operation.x), right = Math.max(x, operation.x);
    const top = Math.min(endY, operation.y), bottom = Math.max(endY, operation.y);
    const boxTop = Math.max(0, top - scrollTop);
    const { style } = box.current;
    style.left = `${left}px`;
    style.top = `${boxTop}px`;
    style.width = `${Math.max(1, right - left)}px`;
    style.height = `${Math.max(1, Math.min(height, bottom - scrollTop) - boxTop)}px`;
    box.current.hidden = false;

    for (const entry of operation.rows) {
      const intersects = entry.bottom > top && entry.top < bottom && entry.right > left && entry.left < right;
      const wasSelected = previous.has(entry.key);
      const selectedNow = intersects ? !(toggle && wasSelected) : (toggle || add) && wasSelected;
      if (wasSelected === selectedNow) {
        if (drawn.delete(entry)) entry.row.classList.remove('clip-marquee-add', 'clip-marquee-remove');
      } else if (!drawn.has(entry)) {
        entry.row.classList.add(selectedNow ? 'clip-marquee-add' : 'clip-marquee-remove');
        drawn.add(entry);
      }
    }
    if (scrollTop !== oldScroll) operation.frame = requestAnimationFrame(drawFrame);
  }

  function finish(event, apply = false) {
    const operation = gesture.current;
    if (!operation || (event && operation.pointer !== event.pointerId)) return;
    cancelAnimationFrame(operation.frame);
    gesture.current = null;
    if (!operation.rows) return;
    if (apply) {
      operation.pointerX = event.clientX;
      operation.pointerY = event.clientY;
      draw(operation, false);
      suppressClick.current = true;
      commit(operation.drawn, operation.previous);
    }
    for (const { row } of operation.drawn) row.classList.remove('clip-marquee-add', 'clip-marquee-remove');
    operation.area.classList.remove('clips-marquee-active');
    if (box.current) box.current.hidden = true;
    if (operation.area.hasPointerCapture(operation.pointer)) operation.area.releasePointerCapture(operation.pointer);
  }

  useLayoutEffect(() => () => finish(), [active, visible, selection, mode, editing]);

  return {
    box,
    pending: () => Boolean(gesture.current),
    blocksDrag: () => actionPress.current || Boolean(gesture.current),
    cancel: () => finish(),
    events: {
      onPointerDown: start, onPointerMove: move, onPointerUp: (event) => finish(event, true),
      onPointerCancel: finish, onLostPointerCapture: finish,
      onClickCapture(event) {
        if (suppressClick.current && event.detail) { event.stopPropagation(); event.preventDefault(); }
      },
    },
  };
}

const trackDragType = 'application/x-lineup-tracks';
let trackDrag = null;

export function draggedTracks(event) {
  return trackDrag && (!event || Array.prototype.includes.call(event.dataTransfer.types, trackDragType)) ? trackDrag : null;
}

function hoverPlaylists(showPlaylists) {
  const tab = document.getElementById('tab-playlists');
  let timer = null;
  let entered = false;
  function leave() {
    clearTimeout(timer);
    timer = null;
    tab.classList.remove('clips-tab-drop');
  }
  function hover(event) {
    event.preventDefault();
    event.dataTransfer.dropEffect = 'none';
    if (timer !== null || entered) return;
    tab.classList.add('clips-tab-drop');
    timer = setTimeout(() => {
      leave();
      entered = true;
      showPlaylists();
    }, 350);
  }
  function dragLeave(event) { if (!tab.contains(event.relatedTarget)) leave(); }
  tab.addEventListener('dragover', hover);
  tab.addEventListener('dragleave', dragLeave);
  return () => {
    leave();
    tab.removeEventListener('dragover', hover);
    tab.removeEventListener('dragleave', dragLeave);
  };
}

function clearMarker(reorder) {
  if (!reorder?.marker) return;
  reorder.marker.classList.remove(reorder.mark);
  reorder.marker = null;
}

function markDrop(reorder, event) {
  let row = event.target.closest('.clip-row');
  if (!row && (event.target === event.currentTarget || event.target.closest('.clips-end'))) {
    const last = event.currentTarget.querySelector('.clip-row:last-child');
    if (last && event.clientY >= last.getBoundingClientRect().bottom) row = last;
  }
  if (!row) {
    clearMarker(reorder);
    return false;
  }
  const bounds = row.getBoundingClientRect();
  const after = event.clientY > bounds.top + bounds.height / 2;
  const mark = after ? 'clips-drop-after' : 'clips-drop-before';
  if (reorder.marker === row && reorder.mark === mark) return true;
  clearMarker(reorder);
  let next = after ? row.nextElementSibling : row;
  while (next && reorder.moving.has(next.dataset.clipKey)) next = next.nextElementSibling;
  const before = next?.dataset.clipKey ?? null;
  if (before === reorder.unchanged) return false;
  reorder.before = before;
  reorder.marker = row;
  reorder.mark = mark;
  row.classList.add(mark);
  return true;
}

export function useClipDrag({ playlist, ordering, visible, active, canTransfer, showPlaylists, move, dropTracks }) {
  const local = useRef(null);
  const external = useRef(null);

  function start(event, row, keys, reorder) {
    trackDrag?.finish();
    event.dataTransfer.setData(trackDragType, 'clips');
    event.dataTransfer.effectAllowed = canTransfer ? 'copyMove' : 'move';
    const stopHover = canTransfer && showPlaylists && hoverPlaylists(showPlaylists);
    const source = { playlist, keys, reorder, row, finish, clearTarget: null };
    function finish() {
      if (trackDrag !== source) return;
      trackDrag = local.current = null;
      clearMarker(source.reorder);
      source.clearTarget?.();
      if (stopHover) stopHover();
      window.removeEventListener('dragend', finish, true);
      window.removeEventListener('pagehide', finish);
    }
    local.current = trackDrag = source;
    window.addEventListener('dragend', finish, true);
    window.addEventListener('pagehide', finish);
  }

  function hover(event) {
    const source = draggedTracks(event);
    if (source && source === local.current && source.reorder && markDrop(source.reorder, event)) {
      event.preventDefault();
      event.dataTransfer.dropEffect = 'move';
    } else if (source && source.playlist !== playlist && dropTracks) {
      event.preventDefault();
      event.dataTransfer.dropEffect = event.altKey ? 'move' : 'copy';
      if (!external.current) {
        source.clearTarget?.();
        const area = event.currentTarget;
        area.classList.add('clips-drop-target');
        external.current = source.clearTarget = () => {
          area.classList.remove('clips-drop-target');
          external.current = source.clearTarget = null;
        };
      }
      return;
    }
    external.current?.();
  }

  function drop(event) {
    external.current?.();
    const source = draggedTracks(event);
    if (!source) return;
    if (source === local.current) {
      const { reorder, keys } = source;
      if (!reorder || !markDrop(reorder, event)) return;
      source.finish();
      event.preventDefault();
      move(keys, reorder.before, reorder.version);
    } else if (source.playlist !== playlist && dropTracks) {
      event.preventDefault();
      dropTracks({ playlist: source.playlist, keys: source.keys, move: event.altKey });
    }
  }

  useLayoutEffect(() => () => local.current?.finish(), []);
  useLayoutEffect(() => () => external.current?.(), [active]);
  useLayoutEffect(() => {
    // Removing the dragged row can prevent a native dragend from reaching us.
    if (local.current && !local.current.row.isConnected) local.current.finish();
  }, [visible]);
  useLayoutEffect(() => () => {
    if (!local.current) return;
    clearMarker(local.current.reorder);
    local.current.reorder = null;
  }, [ordering, playlist]);

  return {
    start,
    events: {
      onDragOver: hover, onDrop: drop,
      onDragLeave(event) {
        if (event.currentTarget.contains(event.relatedTarget)) return;
        clearMarker(local.current?.reorder);
        external.current?.();
      },
    },
  };
}

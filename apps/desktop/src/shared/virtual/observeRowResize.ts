//! Schedules row measurements outside the observer's layout pass.
export function observeRowResize(node: Element, measure: () => void) {
  let frame: number | null = null;
  // Measuring a row changes its ancestor's spacer height. Doing that during
  // resize delivery re-notifies a shallower observer and drops a notification.
  const observer = new ResizeObserver(() => {
    if (frame === null) {
      frame = requestAnimationFrame(() => {
        frame = null;
        measure();
      });
    }
  });
  observer.observe(node);
  return () => {
    observer.disconnect();
    if (frame !== null) cancelAnimationFrame(frame);
  };
}

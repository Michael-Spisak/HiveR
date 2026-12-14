import { DestroyRef, inject } from '@angular/core';

/** Calls `load` now and every `ms` while the tab is visible. Use it in a component's constructor. */
export function poll(load: () => Promise<unknown>, ms = 5000): void {
  // A failed refresh keeps what is on screen; the next one tries again.
  const run = () => void load().catch(() => undefined);
  const timer = setInterval(() => {
    if (document.visibilityState === 'visible') run();
  }, ms);
  inject(DestroyRef).onDestroy(() => clearInterval(timer));
  run();
}

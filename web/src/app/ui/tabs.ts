import { DestroyRef, Directive, ElementRef, afterNextRender, inject } from '@angular/core';
import { NavigationEnd, Router } from '@angular/router';
import { filter } from 'rxjs';

/** Put on a `nav` of router links. A 2 px accent underline slides to the active link (`a.on`). */
@Directive({ selector: '[appTabs]', host: { class: 'tabs' } })
export class Tabs {
  private el = inject<ElementRef<HTMLElement>>(ElementRef).nativeElement;
  private placed = false;

  constructor() {
    const router = inject(Router);
    const destroy = inject(DestroyRef);
    afterNextRender(() => {
      this.measure();
      const sub = router.events
        .pipe(filter((e) => e instanceof NavigationEnd))
        .subscribe(() => setTimeout(() => this.measure()));
      const ro =
        typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => this.measure());
      ro?.observe(this.el);
      this.el.querySelectorAll('a').forEach((a) => ro?.observe(a));
      // routerLinkActive sets `on` after the first render
      const mo = new MutationObserver(() => this.measure());
      mo.observe(this.el, { attributes: true, attributeFilter: ['class'], subtree: true });
      destroy.onDestroy(() => {
        sub.unsubscribe();
        ro?.disconnect();
        mo.disconnect();
      });
    });
  }

  private measure(): void {
    const on = this.el.querySelector<HTMLElement>('a.on');
    // only touch the class when it changes, or the observer would call measure again
    if (this.el.classList.contains('measured') !== !!on) this.el.classList.toggle('measured', !!on);
    if (!on) return;
    // slide only after the underline has a first place, so it does not fly in on page load
    if (!this.placed) {
      this.placed = true;
      requestAnimationFrame(() => requestAnimationFrame(() => this.el.classList.add('animate')));
    }
    this.el.style.setProperty('--ind-x', `${on.offsetLeft}px`);
    this.el.style.setProperty('--ind-w', `${on.offsetWidth}`);
  }
}

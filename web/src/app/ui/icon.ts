import {
  ChangeDetectionStrategy,
  Component,
  Directive,
  ElementRef,
  Renderer2,
  computed,
  effect,
  inject,
  input,
} from '@angular/core';
import {
  AppWindow,
  ArrowRight,
  Bot,
  Check,
  CircleCheck,
  CirclePause,
  Copy,
  Hexagon,
  LayoutGrid,
  ListChecks,
  LogIn,
  LogOut,
  Monitor,
  Moon,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  ScrollText,
  Server,
  ShieldCheck,
  Sun,
  Trash2,
  TriangleAlert,
  Unplug,
  X,
} from 'lucide';

type Node = [string, Record<string, string>];
const icons: Record<string, Node[]> = {
  'app-window': AppWindow as Node[],
  'arrow-right': ArrowRight as Node[],
  bot: Bot as Node[],
  check: Check as Node[],
  'circle-check': CircleCheck as Node[],
  'circle-pause': CirclePause as Node[],
  copy: Copy as Node[],
  'layout-grid': LayoutGrid as Node[],
  'list-checks': ListChecks as Node[],
  'log-in': LogIn as Node[],
  'log-out': LogOut as Node[],
  monitor: Monitor as Node[],
  moon: Moon as Node[],
  plus: Plus as Node[],
  power: Power as Node[],
  'refresh-cw': RefreshCw as Node[],
  'rotate-ccw': RotateCcw as Node[],
  'scroll-text': ScrollText as Node[],
  server: Server as Node[],
  'shield-check': ShieldCheck as Node[],
  sun: Sun as Node[],
  'trash-2': Trash2 as Node[],
  'triangle-alert': TriangleAlert as Node[],
  unplug: Unplug as Node[],
  x: X as Node[],
  hexagon: Hexagon as Node[],
};

/** Sets the attributes of one SVG child from the Lucide icon data. */
@Directive({ selector: '[appIconAttrs]' })
export class IconAttrs {
  private el = inject(ElementRef<Element>);
  private r = inject(Renderer2);
  readonly appIconAttrs = input.required<Record<string, string>>();
  constructor() {
    effect(() => {
      for (const [k, v] of Object.entries(this.appIconAttrs()))
        this.r.setAttribute(this.el.nativeElement, k, v);
    });
  }
}

@Component({
  selector: 'app-icon',
  imports: [IconAttrs],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `<svg
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="2"
    stroke-linecap="round"
    stroke-linejoin="round"
    aria-hidden="true"
    focusable="false"
  >
    @for (n of nodes(); track $index) {
      @switch (n[0]) {
        @case ('path') {
          <path [appIconAttrs]="n[1]" />
        }
        @case ('circle') {
          <circle [appIconAttrs]="n[1]" />
        }
        @case ('rect') {
          <rect [appIconAttrs]="n[1]" />
        }
        @case ('line') {
          <line [appIconAttrs]="n[1]" />
        }
        @case ('ellipse') {
          <ellipse [appIconAttrs]="n[1]" />
        }
        @case ('polyline') {
          <polyline [appIconAttrs]="n[1]" />
        }
      }
    }
  </svg>`,
  styles: `
    :host {
      display: inline-flex;
      inline-size: 1.25em;
      block-size: 1.25em;
      flex: none;
    }
    svg {
      inline-size: 100%;
      block-size: 100%;
    }
  `,
})
export class Icon {
  readonly name = input.required<string>();
  protected nodes = computed(() => icons[this.name()] ?? icons['app-window']);
}

import { ChangeDetectionStrategy, Component, computed, inject, input } from '@angular/core';
import type { Key } from '../core/en';
import { I18n } from '../core/i18n';
import { Icon } from './icon';

/** A state as icon plus word, never color alone. */
const LOOK: Record<string, ['ok' | 'warn' | 'bad' | '', string]> = {
  DONE: ['ok', 'circle-check'],
  online: ['ok', 'circle-check'],
  loaded: ['ok', 'circle-check'],
  open: ['ok', 'circle-check'],
  RUNNING: ['', 'refresh-cw'],
  PENDING: ['', 'circle-pause'],
  RETRYING: ['warn', 'rotate-ccw'],
  draining: ['warn', 'circle-pause'],
  DEAD: ['bad', 'triangle-alert'],
  FAILED: ['bad', 'triangle-alert'],
  offline: ['bad', 'unplug'],
  disabled: ['bad', 'power'],
  error: ['bad', 'triangle-alert'],
};

@Component({
  selector: 'app-state',
  imports: [Icon],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `<span class="badge" [class]="look()[0]"
    ><app-icon [name]="look()[1]" />{{ text() }}</span
  >`,
})
export class State {
  private i18n = inject(I18n);
  readonly value = input.required<string>();
  protected look = computed(() => LOOK[this.value()] ?? ['', 'circle-pause']);
  protected text = computed(() => {
    const key = `state.${this.value()}` as Key;
    const t = this.i18n.t(key);
    return t === undefined ? this.value() : t;
  });
}

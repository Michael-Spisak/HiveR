import {
  ChangeDetectionStrategy,
  Component,
  ElementRef,
  OnInit,
  effect,
  inject,
  viewChild,
} from '@angular/core';
import { Router, RouterLink, RouterLinkActive, RouterOutlet } from '@angular/router';
import { Dialogs } from './core/dialogs';
import type { Key } from './core/en';
import { I18n } from './core/i18n';
import { Session } from './core/session';
import { ThemeService } from './core/theme';
import { ToastService } from './core/toast';
import { Icon } from './ui/icon';
import { Tabs } from './ui/tabs';

@Component({
  selector: 'app-root',
  imports: [RouterOutlet, RouterLink, RouterLinkActive, Icon, Tabs],
  changeDetection: ChangeDetectionStrategy.OnPush,
  templateUrl: './app.html',
  styleUrl: './app.css',
})
export class App implements OnInit {
  protected i18n = inject(I18n);
  protected session = inject(Session);
  protected theme = inject(ThemeService);
  protected toasts = inject(ToastService);
  protected dialogs = inject(Dialogs);
  private router = inject(Router);
  private confirmBox = viewChild<ElementRef<HTMLDialogElement>>('confirmBox');

  protected readonly links: { path: string; icon: string; label: Key }[] = [
    { path: '/', icon: 'layout-grid', label: 'nav.overview' },
    { path: '/jobs', icon: 'list-checks', label: 'nav.jobs' },
    { path: '/nodes', icon: 'server', label: 'nav.nodes' },
    { path: '/apps', icon: 'app-window', label: 'nav.apps' },
    { path: '/models', icon: 'bot', label: 'nav.models' },
    { path: '/updates', icon: 'refresh-cw', label: 'nav.updates' },
    { path: '/audit', icon: 'scroll-text', label: 'nav.audit' },
  ];

  constructor() {
    effect(() => {
      const box = this.confirmBox()?.nativeElement;
      if (!box) return;
      if (this.dialogs.confirmReq() && !box.open) box.showModal();
      if (!this.dialogs.confirmReq() && box.open) box.close();
    });
  }

  ngOnInit(): void {
    document.documentElement.lang = this.i18n.lang();
    void this.session.refresh();
  }

  protected modeIcon(): string {
    return { light: 'sun', dark: 'moon', auto: 'monitor' }[this.theme.mode()];
  }

  protected async signOut(): Promise<void> {
    await this.session.signOut();
    // Leaving the page drops everything that was loaded.
    window.location.assign('/');
  }

  protected answer(ok: boolean): void {
    this.dialogs.confirmReq()?.resolve(ok);
  }
}

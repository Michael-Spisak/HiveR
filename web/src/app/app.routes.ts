import { Routes } from '@angular/router';
import { signedIn, signedOutMatch } from './core/guards';

export const routes: Routes = [
  {
    path: '',
    pathMatch: 'full',
    canMatch: [signedOutMatch],
    title: 'HiveR',
    loadComponent: () => import('./pages/landing').then((m) => m.Landing),
  },
  {
    path: '',
    canActivateChild: [signedIn],
    children: [
      {
        path: '',
        pathMatch: 'full',
        title: 'Overview · HiveR',
        loadComponent: () => import('./pages/overview').then((m) => m.OverviewPage),
      },
      {
        path: 'jobs',
        title: 'Jobs · HiveR',
        loadComponent: () => import('./pages/jobs').then((m) => m.JobsPage),
      },
      {
        path: 'nodes',
        title: 'Nodes · HiveR',
        loadComponent: () => import('./pages/nodes').then((m) => m.NodesPage),
      },
      {
        path: 'apps',
        title: 'Apps · HiveR',
        loadComponent: () => import('./pages/apps').then((m) => m.AppsPage),
      },
      {
        path: 'models',
        title: 'Models · HiveR',
        loadComponent: () => import('./pages/models').then((m) => m.ModelsPage),
      },
      {
        path: 'updates',
        title: 'Updates · HiveR',
        loadComponent: () => import('./pages/updates').then((m) => m.UpdatesPage),
      },
      {
        path: 'audit',
        title: 'Audit log · HiveR',
        loadComponent: () => import('./pages/audit').then((m) => m.AuditPage),
      },
    ],
  },
  {
    path: '**',
    title: 'Page not found · HiveR',
    loadComponent: () => import('./pages/not-found').then((m) => m.NotFound),
  },
];

import { inject } from '@angular/core';
import { CanActivateFn, CanMatchFn } from '@angular/router';
import { Session } from './session';

async function who(s: Session) {
  return s.loaded() ? s.me() : s.refresh();
}

/** Lets the public start page match `/`. Signed-in people fall through to the overview. */
export const signedOutMatch: CanMatchFn = async () => !(await who(inject(Session)));

/** The server runs the sign-in, so this leaves the app. */
export const signedIn: CanActivateFn = async () => {
  if (await who(inject(Session))) return true;
  window.location.assign('/auth/login');
  return false;
};

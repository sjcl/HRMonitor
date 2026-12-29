declare const __APP_NAME__: string;

/** The service name, from config/brand.json (see build/brand.ts). */
export const APP_NAME: string = __APP_NAME__;

/** `"<page> | <service>"` for document.title. */
export function pageTitle(page: string): string {
  return `${page} | ${APP_NAME}`;
}

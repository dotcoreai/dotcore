/** Changes the simulated browser's address without navigation. */
export function setTestBrowserUrl(url: string) {
  const { jsdom } = globalThis as unknown as JsdomLocationEnvironment;
  jsdom.reconfigure({ url });
}

interface JsdomLocationEnvironment {
  jsdom: { reconfigure(options: { url: string }): void };
}

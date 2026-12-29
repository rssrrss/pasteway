// Chrome wants a service worker with a fetch handler before it offers install.
// It caches nothing: clipboard data must never be stored by the page.
self.addEventListener("fetch", () => {});

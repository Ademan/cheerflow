// Entry point of a nostr-pow-worker Web Worker; start it as a module worker.
// The wasm-bindgen glue and the wasm binary are passed as `glue` and `wasm` in
// the query string, so the page can serve them under hashed names.
const params = new URL(self.location.href).searchParams;
import(params.get("glue"))
    .then(async (glue) => {
        await glue.default({ module_or_path: params.get("wasm") });
        glue.run_worker();
    })
    .catch((error) => {
        self.postMessage(JSON.stringify({ type: "failed", message: String(error) }));
    });

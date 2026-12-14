import { WASI } from "node:wasi";
import fs from "node:fs";

const wasmPath = process.argv[2];
const args = process.argv.slice(3);
const wasi = new WASI({
  version: "preview1",
  args: ["conformance", ...args],
  env: {},
  preopens: {},
});
const bytes = fs.readFileSync(wasmPath);
try {
  const { instance } = await WebAssembly.instantiate(bytes, {
    wasi_snapshot_preview1: wasi.wasiImport,
  });
  if (instance.exports._start) {
    wasi.start(instance);
  } else if (instance.exports.main) {
    const rc = instance.exports.main(0, 0);
    console.log(`WASI main returned ${rc}`);
  } else {
    console.error("no _start/main export");
    process.exit(2);
  }
} catch (e) {
  console.error(e);
  process.exit(1);
}

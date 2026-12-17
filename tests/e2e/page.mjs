// runs the served page's script with every browser object stubbed out, then
// prints the JSON of an expression read from stdin, so tests can call the
// page's own functions on data of their choosing.
import {readFileSync} from "node:fs"
import vm from "node:vm"

const html = readFileSync(process.argv[2], "utf8")
const script = html.slice(html.indexOf("<script>") + "<script>".length, html.lastIndexOf("</script>"))
const stub = new Proxy(function () {}, {
  get: (_, key) => key === Symbol.toPrimitive ? () => "" : key === "then" ? undefined : stub,
  apply: () => stub,
  construct: () => stub,
  set: () => true,
})
const stored = new Map(process.argv[3] ? Object.entries(JSON.parse(process.argv[3])) : [])
const localStorage = {getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, String(value)),
  removeItem: key => stored.delete(key)}
const elements = new Map()
const element = id => {
  if (!elements.has(id)) {
    const props = {}
    elements.set(id, new Proxy(props, {
      get: (target, key) => key in target ? target[key] : stub[key],
      set: (target, key, value) => { target[key] = value; return true },
    }))
  }
  return elements.get(id)
}
const document = new Proxy({getElementById: element}, {
  get: (target, key) => key in target ? target[key] : stub[key],
})
const builtins = {console, Math, JSON, Date, Number, String, Array, Object, Promise, Map, Set, Symbol, Boolean,
  RegExp, Error, Infinity, NaN, isFinite, parseFloat, parseInt, URLSearchParams, Intl, localStorage, document,
  WebAssembly, Uint8Array, Float64Array, atob}
const context = vm.createContext(new Proxy(builtins, {
  has: () => true,
  get: (target, key) => key in target ? target[key] : stub,
}))
const expression = readFileSync(0, "utf8")
console.log(vm.runInContext(`${script}\n;JSON.stringify(${expression})`, context))

// CommonJS entry for require("heifer-js/heic-decode"); the package itself is ESM.
function call(method, args) {
  return import("./heic-decode.js").then((mod) => mod[method](...args));
}

function decode(options) {
  return call("decode", [options]);
}

decode.all = function all(options) {
  return call("decodeAll", [options]);
};

module.exports = decode;

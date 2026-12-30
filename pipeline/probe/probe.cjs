// Used by scripts/template-check.sh: prints what app code can see while the recipe builds it. Never shipped.
const net = require("node:net"), dns = require("node:dns"), fs = require("node:fs"), os = require("node:os");
const where = process.argv[2] || "node";
const say = (key, value) => console.log(`PERCH-PROBE ${where} ${key}: ${value}`);
const env = Object.keys(process.env).sort();
say("uid", process.getuid());
say("env", env.join(" "));
say("secret-like env", env.filter((k) => /TOKEN|SECRET|PASSWORD|KEY|CREDENTIAL|AUTH/i.test(k)).join(" ") || "none");
say("interfaces", Object.keys(os.networkInterfaces()).join(" "));
for (const p of ["/var/run/docker.sock", "/run/secrets", "/run/buildkit", "/root/.docker", "/root/.npmrc", `${os.homedir()}/.npmrc`]) {
  say(`exists ${p}`, fs.existsSync(p));
}
const tryConnect = (host, port) => new Promise((resolve) => {
  const s = net.connect({ host, port, timeout: 3000 });
  s.on("connect", () => { s.destroy(); resolve("connected"); });
  s.on("timeout", () => { s.destroy(); resolve("timeout"); });
  s.on("error", (e) => resolve(e.code || e.message));
});
(async () => {
  say("dns registry.npmjs.org", await new Promise((r) => dns.lookup("registry.npmjs.org", (e, a) => r(e ? e.code : a))));
  for (const [h, p] of [["1.1.1.1", 443], ["172.17.0.1", 80], ["169.254.169.254", 80]]) say(`tcp ${h}:${p}`, await tryConnect(h, p));
})();

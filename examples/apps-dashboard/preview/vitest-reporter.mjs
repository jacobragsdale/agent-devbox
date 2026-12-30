// Tells perch-preview how the page tests go, one JSON object a line, in the file named by PERCH_PREVIEW_TESTS.
//
//   {"event":"start","file":F,"test":T}
//   {"event":"result","file":F,"test":T,"state":"passed|failed|skipped","errors":[E],"stderr":"..."}
//   {"event":"file","file":F,"state":"failed","errors":[E]}      a file that could not be loaded
//   {"event":"end","errors":[E]}                                  errors that belong to no test
//   E = {"name","message","diff","frames":[{"file","line"}]}
//
// Each line is written at once, so when a test never ends and the run is killed, the last `start` names it.
import { appendFileSync } from "node:fs";

const MAX_TEXT = 100_000;
const clip = (text) => String(text ?? "").slice(0, MAX_TEXT);

function write(line) {
  appendFileSync(process.env.PERCH_PREVIEW_TESTS, `${JSON.stringify(line)}\n`);
}

function described(error) {
  const frames = (error.stacks ?? []).map(({ file, line }) => ({ file, line }));
  return { diff: clip(error.diff), frames, message: clip(error.message), name: String(error.name ?? "Error") };
}

export default class {
  #stderr = new Map();

  onUserConsoleLog(log) {
    if (log.type === "stderr" && log.taskId !== undefined) {
      this.#stderr.set(log.taskId, clip((this.#stderr.get(log.taskId) ?? "") + log.content));
    }
  }

  onTestCaseReady(test) {
    write({ event: "start", file: test.module.moduleId, test: test.fullName });
  }

  onTestCaseResult(test) {
    const { errors, state } = test.result();
    write({
      errors: (errors ?? []).map(described),
      event: "result",
      file: test.module.moduleId,
      state,
      stderr: state === "failed" ? (this.#stderr.get(test.id) ?? "") : "",
      test: test.fullName,
    });
    this.#stderr.delete(test.id);
  }

  onTestModuleEnd(module) {
    const errors = module.errors();
    if (errors.length > 0) {
      write({ errors: errors.map(described), event: "file", file: module.moduleId, state: "failed" });
    }
  }

  onTestRunEnd(_modules, errors) {
    write({ errors: errors.map(described), event: "end" });
  }
}

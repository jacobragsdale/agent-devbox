#!/usr/bin/env python3
"""Writes `reference/`, the documentation a builder's agent finds in the app's folder.

The packages are not on a builder's computer, so their types and examples have to be. This
takes them from the Basis UI package the template pins: one index, and one short page per
component with its props and an example. An example is kept only if it type-checks against
that same package, because the package's own examples sometimes use newer props.

    templates/dashboard/reference.py <basis-ui-x.y.z.tgz> <development image>

Run it after changing the Basis UI version, and commit the result.
"""

import json
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
OUT = HERE / "reference"
ANALYTICS = ("Chart", "ParallaxProvider")
FORMATS_TYPE = 'LayoutFor<NoInfer<TRow>>["formats"]'
# Named in the package's own prose, but not exported by it.
ABSENT = re.compile(r"\b(?:DataTable|FilterBar|Sparkline|Timeline|Formatted|Grid|useDataset|parallax)\b", re.I)

CHART_SETTINGS = """/** `settings`, each one optional. */
interface ChartSettings {
  /** Bars or areas of several `y` columns or a `series` on top of each other. */
  readonly stacked?: boolean;
  /** Bars that run sideways, for long names. */
  readonly horizontal?: boolean;
  /** `false` draws a full pie instead of a ring. */
  readonly donut?: boolean;
  /** Writes each value on its bar or slice. */
  readonly labels?: boolean;
  /** Columns drawn against a second axis on the right. */
  readonly y_right?: readonly string[];
  readonly log_y?: boolean;
  /** `"tenor"` spaces 2Y, 5Y and 10Y by their length. */
  readonly axis?: "value" | "tenor";
}
/** `kind`: "line" | "area" | "bar" | "scatter" | "heatmap" | "histogram" | "pie" | "waterfall" */"""

CHART_FORMATS = """/** `formats`: how one column's numbers are written. */
interface ColumnFormat {
  /** 2 unless set. */
  readonly decimals?: number;
  /** Writes a fraction as a percentage: 0.05 is 5%. */
  readonly percent?: boolean;
  /** 84000 is 84K with `"thousands"`. */
  readonly abbreviate?: "thousands" | "millions" | "billions";
}"""

# Tried in the preview's own browser: the types do not say any of this.
CHART_WORDS = """## Words and numbers on a chart

- **Two or more values side by side** need one row per value and a `series` column with the words for the legend, such
  as `{ month: "Jan 2026", kind: "Joiners", people: 14 }` with `y="people"` and `series="kind"`. With a list of `y`
  columns the legend says `sum(joiners)`.
- **A bar's `x` is shown as it is in the rows**, in their order. Give a month as text, such as `"Jan 2026"`.
- **A line or an area needs dates**, such as `"2026-01-01"`, or numbers along `x`. It writes the months itself.
- **Set `formats` for every number**, such as `formats={{ people: { decimals: 0 } }}`. There is no currency sign: put it
  in the heading, such as `Cost by vendor ($)`.
"""

ap_index = re.compile(r'^import \{ (.+?) \} from "\./(.+?)\.mjs";$', re.M)


def clean(text: str) -> str:
    """The declarations without what only a compiler needs."""
    text = re.sub(r"^import .*?;\n", "", text, flags=re.M | re.S)
    text = re.sub(r"\n?export \{.*?\};?\s*$", "\n", text, flags=re.S)
    text = re.sub(
        r"\} & \(\{\n  readonly class: ClassValue;.*?\}\)\) \| undefined\) => string;",
        "};",
        text,
        flags=re.S,
    )
    text = re.sub(r"declare const (\w+): \(props\?: \(\{", r"declare const \1: {", text)
    text = text.replace("declare function ", "function ").replace("declare const ", "const ")
    text = re.sub(r" \| null \| undefined;", ";", text)
    text = re.sub(r" \| undefined;", ";", text)
    return text.strip() + "\n"


def split_docs(text: str):
    """The first documentation block that has an example: prose, use, example."""
    for block in re.findall(r"/\*\*(.*?)\*/", text, flags=re.S):
        if "@use" not in block and "@example" not in block:
            continue
        body = re.sub(r"^\s*\* ?", "", block, flags=re.M).strip()
        parts = re.split(r"^@(\w+)\s*", body, flags=re.M)
        found = {"about": parts[0].strip()}
        for name, value in zip(parts[1::2], parts[2::2]):
            found.setdefault(name, value.strip())
        example = re.search(r"```tsx\n(.*?)```", found.get("example", ""), flags=re.S)
        return found["about"], found.get("use", ""), example.group(1) if example else ""
    return "", "", ""


def one_line(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def without_absent(text: str) -> str:
    """`text` without the sentences that send a reader to something this version does not have."""
    sentences = re.split(r"(?<=[.;])\s+(?=[A-Za-z`])", one_line(text))
    return re.sub(r";$", ".", " ".join(s for s in sentences if not ABSENT.search(s)))


def first_sentence(text: str) -> str:
    return re.split(r"(?<=[.])\s+(?=[A-Z`])", one_line(text))[0]


def check(examples: dict[str, str], image: str) -> set[str]:
    """Names of the examples that type-check in the development image."""
    scratch = HERE.parent.parent / "target-scratch"
    scratch.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch) as tmp:
        work = pathlib.Path(tmp)
        subprocess.run([sys.executable, HERE.parent / "render.py", HERE, work / "repo"], check=True)
        folder = work / "repo/frontend/src/examples"
        folder.mkdir()
        for name, code in examples.items():
            (folder / f"{name}.tsx").write_text(code + "\nexport {};\n")
        script = "perch-app-install >/dev/null && cd frontend && node_modules/.bin/tsc --noEmit --noUnusedLocals false"
        done = subprocess.run(
            ["docker", "run", "--rm", "--network=none", "--memory=2g", "--cpus=2", "--user", "0",
             "--volume", f"{work / 'repo'}:/source:ro", image, "bash", "-c",
             f"mkdir -p /work/repo && cp -r /source/. /work/repo/ && cd /work/repo && {script}"],
            capture_output=True, text=True, check=False,
        )
        lines = done.stdout.splitlines()
        if done.returncode and not any("error TS" in line for line in lines):
            sys.exit(f"the type check did not run:\n{done.stdout}\n{done.stderr}")
        failed = {m.group(1) for line in lines if (m := re.match(r"src/examples/([\w-]+)\.tsx\(", line))}
        other = [line for line in lines if "error TS" in line and "src/examples/" not in line]
        if other:
            sys.exit("the starter itself does not type-check:\n" + "\n".join(other))
        for line in lines:
            print("  dropped example:", line[:160])
        return set(examples) - failed


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    tarball, image = sys.argv[1:]
    with tarfile.open(tarball) as tar:
        files = {
            m.name.removeprefix("package/"): tar.extractfile(m).read().decode()
            for m in tar.getmembers()
            if m.isfile() and m.name.endswith((".d.mts", "package.json", "/theme.css"))
        }
    version = json.loads(files["package.json"])["version"]
    pages, icons, values = {}, [], []
    # What an app's own element may be coloured with. The rest belongs to the components.
    names = dict.fromkeys(re.findall(r"--color-([a-z][a-z0-9-]*):", files["src/styles/theme.css"]))
    colours = [n for n in names if not re.search(r"^(sidebar|syntax|seq|div|env|control|popover)|-(active|hover|rule|edge)$", n)]
    for names, path in ap_index.findall(files["dist/index.d.mts"]):
        names = [n.strip() for n in names.split(",")]
        if path.startswith("vendor/lucide/"):
            icons += names
            continue
        about, use, example = split_docs(files[f"dist/{path}.d.mts"])
        if not path.startswith("components/") or not (about or use):
            values += names
            continue
        pages[path.removeprefix("components/")] = {
            "names": [n for n in names if not n.endswith(("Props", "Variants"))],
            "about": about, "use": use, "example": example,
            "types": clean(files[f"dist/{path}.d.mts"]),
        }

    analytics = files["analytics/index.d.mts"]
    at = analytics.index
    doc = at("/** A chart of a dataset, as a layout")
    _, _, example = split_docs(analytics[doc:at("declare function Chart<")])
    types = analytics[at("/** What a small chart draws"):at("/** `<Chart>` over a dataset that `useDataset` loads. */\n/**")]
    types += analytics[at("/** `<Chart>` over rows the page holds."):at("type ChartProps =")]
    types += analytics[at("/** What every form of `<Chart>`"):at("/** `<Chart>` over a dataset that `useDataset` loads. */")]
    pages["chart"] = {
        "names": list(ANALYTICS),
        "about": "A line, area, bar, scatter, heatmap, histogram, pie or waterfall chart of rows the page holds.",
        "use": "For every chart: give it the rows, its `kind`, the `x` column and the `y` column or columns.",
        "example": example,
        "types": f"{CHART_SETTINGS}\n{CHART_FORMATS}\n"
        + clean(types).replace(FORMATS_TYPE, "Partial<Record<ColumnOf<TRow>, ColumnFormat>>"),
    }

    kept = check({name: p["example"] for name, p in pages.items() if p["example"]}, image)
    if OUT.exists():
        shutil.rmtree(OUT)
    (OUT / "components").mkdir(parents=True)
    index = [
        f"# Basis UI {version}: everything a page can use",
        "",
        "Read the page of a component in `components/` before you use one that this app does not use yet. It has the",
        "exact props and an example that works. What is not listed here does not exist in this version.",
        "",
        'Import from `"@basis/ui"`. Only the chart comes from `"@basis/ui/analytics"`.',
        "",
        "| Page | Exports | For |",
        "| --- | --- | --- |",
    ]
    for name, p in sorted(pages.items()):
        body = [f"# {', '.join(p['names'][:3])}{' and parts' if len(p['names']) > 3 else ''}", ""]
        source = "@basis/ui/analytics" if name == "chart" else "@basis/ui"
        body += [f'`import {{ {", ".join(p["names"])} }} from "{source}";`', ""]
        body += [one_line(t) + "\n" for t in map(without_absent, (p["about"], p["use"])) if t]
        if name == "chart":
            body += ["Put `ParallaxProvider` around it, as `frontend/src/pages/overdue-chart.tsx` does, and give its parent a height.\n"]
        if name in kept:
            body += ["## Example", "", "```tsx", p["example"].rstrip(), "```", ""]
        if name == "chart":
            body += [CHART_WORDS]
        # The prose and the example are above, so the types keep only the notes on props.
        types = re.sub(r"/\*\*(?:(?!\*/).)*?@(?:use|example)(?:(?!\*/).)*?\*/\n?", "", p["types"], flags=re.S)
        body += ["## Props", "", "```ts", types.rstrip(), "```", ""]
        (OUT / "components" / f"{name}.md").write_text("\n".join(body))
        index.append(f"| `components/{name}.md` | {', '.join(p['names'])} | {first_sentence(without_absent(p['use']) or without_absent(p['about']))} |")
    index += ["", "## Colours", "",
              "Only these names exist, after `bg-`, `text-` or `border-`. A shade such as `bg-red-600` draws nothing. A solid",
              "red block is `bg-destructive text-destructive-foreground`; a quiet one is `bg-destructive-subtle text-destructive`.", "",
              ", ".join(colours), ""]
    index += ["## Icons", "", ", ".join(sorted(icons)), "", "## Other exports", "", ", ".join(sorted(values)), "",
              "Basis UI is MIT licensed. These pages are generated from its types by `templates/dashboard/reference.py`.", ""]
    (OUT / "basis-ui.md").write_text("\n".join(index))
    size = sum(f.stat().st_size for f in OUT.rglob("*.md"))
    print(f"{len(pages)} pages, {len(kept)} examples, {size // 1024} KiB")


main()

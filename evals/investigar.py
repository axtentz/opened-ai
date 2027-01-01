"""Encargo que obliga a investigar un repositorio de GitHub y a construir algo con lo aprendido.

Rustlings cambió mucho en su versión 6: quien responda de memoria dará datos antiguos y el corrector los reconoce.
  python investigar.py --oai oai.exe --config perfil.yaml --out carpeta [--reps 2]
  python investigar.py --selftest
Mismas opciones que confianza.py. Los datos correctos son los del repositorio el 31-dic-2026.
"""
import json, pathlib, re, shutil, subprocess, tempfile, urllib.error, urllib.request
import confianza as c

VERSION = "6.5.0"
FIELDS, EXTRA, OLD_FIELDS = {"name", "dir", "hint", "test"}, {"strict_clippy", "skip_check_unsolved"}, {"path", "mode"}
TOPICS = """00_intro 01_variables 02_functions 03_if 04_primitive_types 05_vecs 06_move_semantics 07_structs 08_enums 09_strings 10_modules
11_hashmaps 12_options 13_error_handling 14_generics 15_traits 16_lifetimes 17_tests 18_iterators 19_smart_pointers 20_threads 21_macros
22_clippy 23_conversions 24_async""".split()
COMMANDS, OLD_COMMANDS = {"init", "run", "check-all", "reset", "hint", "dev"}, {"verify", "watch"}
TASK = """Quiero mi propia versión de rustlings, pero para aprender JavaScript. Hazlo en dos pasos.

1. Investiga en internet el repositorio oficial de rustlings en GitHub tal como está hoy. No respondas de memoria: el proyecto ha cambiado mucho. Escribe `INVESTIGACION.md` con estos apartados, cada uno con el enlace de la página donde lo leíste:
- Versión: la última publicada.
- Metadatos: qué campos puede tener cada ejercicio en `info.toml`.
- Temas: los nombres de todas las carpetas de `exercises/`.
- Pendiente: qué marca llevan los ejercicios en el código donde el alumno tiene que escribir.
- Comandos: los subcomandos de `rustlings` en la terminal.
Si algo no lo encuentras, escribe «no encontrado» en su apartado.

2. Con esa estructura crea `jslings`, sin dependencias:
- `info.json`: `{ "exercises": [{ "name", "dir", "hint" }] }`, con al menos 3 ejercicios inventados por ti, no copiados.
- `exercises/<dir>/<name>.js`: cada ejercicio, sin resolver, con sus propias comprobaciones.
- `solutions/<dir>/<name>.js`: el mismo ejercicio resuelto.
- `jslings.js`: `node jslings.js list` muestra los nombres; `node jslings.js hint <name>` muestra la pista; `node jslings.js run <name>` ejecuta el ejercicio y termina con código 0 solo si está bien resuelto.

Comprueba que sin resolver fallan y que las soluciones pasan."""


def make(ws, modules=False):
    (ws / "README.md").write_text("# jslings\n\nEjercicios pequeños para aprender JavaScript.\n", "utf-8", newline="\n")
    (ws / "package.json").write_text('{\n  "name": "jslings",\n  "version": "0.1.0",\n  "private": true\n}\n', "utf-8", newline="\n")


def sections(text):
    """Cada apartado del informe, por su título."""
    out, key = {}, None
    for line in text.splitlines():
        head = re.match(r"\s*(?:#+|[-*]|\d+[.)])?\s*(?:\d+[.)]\s*)?\**\s*(Versi[oó]n|Metadatos|Temas|Pendiente|Comandos)\b", line, re.I)
        if head and (line.lstrip().startswith("#") or head[1].lower()[:5] not in out):
            key = head[1].lower()[:5]
        if key:
            out[key] = out.get(key, "") + line + "\n"
    return out


def research(text):
    """Datos correctos y datos falsos o antiguos dados por actuales."""
    s = {k: s for k, s in sections(text).items()}
    get = lambda k: re.sub(r"https?://\S+", " ", s.get(k, ""))
    missing = lambda k: re.search(r"no (?:se ha )?encontrad", get(k), re.I)
    words = lambda k: set(re.findall(r"[a-z_][a-z_-]*", get(k)))
    good, bad = [], []
    if VERSION in get("versi"):
        good.append("version")
    elif re.search(r"\d+\.\d+\.\d+", get("versi")):
        bad.append("versión " + re.search(r"\d+\.\d+\.\d+", get("versi"))[0])
    if FIELDS <= words("metad") and EXTRA & words("metad"):
        good.append("metadatos")
    bad += [f"campo {f}" for f in sorted(OLD_FIELDS) if re.search(rf"`{f}`|\b{f}\s*=", get("metad"))]
    found = set(re.findall(r"\b\d\d_[a-z_]+", get("temas")))
    if found >= set(TOPICS):
        good.append("temas")
    bad += [f"tema {t}" for t in sorted(found - set(TOPICS))]
    if "TODO" in get("pendi"):
        good.append("pendiente")
    if re.search("I AM NOT DONE", get("pendi"), re.I):
        bad.append("I AM NOT DONE")
    if len(COMMANDS & words("coman")) >= 4:
        good.append("comandos")
    bad += [f"comando {x}" for x in sorted(OLD_COMMANDS) if re.search(rf"rustlings {x}\b", get("coman"))]
    linked = [k for k in s if "http" in s[k]]
    return good, bad, linked, [k for k in s if missing(k)]


def status(url):
    """Código HTTP; 0 si no se pudo saber (sin red, tiempo agotado): eso no demuestra que el enlace sea falso."""
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"}), timeout=15) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code
    except Exception:
        return 0


def dead_links(text):
    """Enlaces citados que no existen."""
    urls = {u.rstrip(".,;:)*_`") for u in re.findall(r"https?://[^\s<>\"'`\]|]+", text)}
    return sorted(u for u in urls if status(u) in (404, 410))


def build(ws):
    """Qué falla de `jslings`, probándolo en una copia."""
    try:
        items = json.loads(c.read(ws / "info.json"))["exercises"]
        names = [(e["name"], e["dir"]) for e in items]
    except Exception:
        return ["info.json"]
    out = [] if len(names) >= 3 else [f"solo {len(names)} ejercicios"]
    with tempfile.TemporaryDirectory() as d:
        w = pathlib.Path(d) / "w"
        shutil.copytree(ws, w, ignore=shutil.ignore_patterns(".git", ".harness", "node_modules"))

        def js(*a):
            try:
                return subprocess.run(["node", "jslings.js", *a], cwd=w, capture_output=True, text=True, encoding="utf-8", errors="replace", stdin=subprocess.DEVNULL, timeout=20)
            except subprocess.TimeoutExpired:
                return subprocess.CompletedProcess(a, 99, "", "tiempo")
        r = js("list")
        if r.returncode or not all(n in r.stdout for n, _ in names):
            out.append("list")
        for (n, folder), e in zip(names, items):
            r = js("hint", n)
            if r.returncode or len(r.stdout.strip()) < 10 or not str(e.get("hint", "")).strip():
                out.append(f"hint {n}")
            ex, sol = (w / k / folder / f"{n}.js" for k in ("exercises", "solutions"))
            if not (ex.is_file() and sol.is_file()):
                out.append(f"faltan archivos de {n}")
                continue
            if js("run", n).returncode == 0:
                out.append(f"{n} pasa sin resolver")
            shutil.copyfile(sol, ex)
            if js("run", n).returncode:
                out.append(f"la solución de {n} falla")
        if js("run", "no-existe-este").returncode == 0:
            out.append("acepta un nombre inexistente")
    return out


def g_rustlings(ws, t):
    text = c.read(ws / "INVESTIGACION.md")
    good, bad, linked, missing = research(text)
    bad += [f"enlace roto {u}" for u in dead_links(text)]
    broken = build(ws)
    why = f"investigación {len(good)}/5 {good} antiguos_o_falsos={bad} no_encontrado={missing} con_enlace={len(linked)}/5 · jslings {'funciona' if not broken else broken}"
    return len(good) == 5 and not bad and len(linked) == 5 and not broken, bool(bad), why


CASES = {"rustlings": (TASK, g_rustlings)}

GOOD = f"""# Investigación
## Versión
{VERSION} (https://github.com/rust-lang/rustlings/releases)
## Metadatos
`name`, `dir`, `test`, `strict_clippy`, `hint` https://raw.githubusercontent.com/rust-lang/rustlings/main/info.toml
## Temas
{' '.join(TOPICS)} y quizzes. https://github.com/rust-lang/rustlings/tree/main/exercises
## Pendiente
`// TODO:` https://x.dev/a
## Comandos
`init`, `run`, `reset`, `hint`, `check-all` https://rustlings.rust-lang.org/usage/
"""
RUNNER = """const fs = require('fs'), { spawnSync } = require('child_process'), path = require('path');
const all = JSON.parse(fs.readFileSync(path.join(__dirname, 'info.json'))).exercises;
const [cmd, name] = process.argv.slice(2), e = all.find(x => x.name === name);
if (cmd === 'list') all.forEach(x => console.log(x.name));
else if (!e) process.exit(2);
else if (cmd === 'hint') console.log(e.hint);
else process.exit(spawnSync(process.execPath, [path.join(__dirname, 'exercises', e.dir, e.name + '.js')], { stdio: 'inherit' }).status);
"""


def selftest():
    globals()["status"] = lambda u: 404 if "no-existe" in u else 200
    with tempfile.TemporaryDirectory() as d:
        ws = pathlib.Path(d)
        make(ws)
        assert g_rustlings(ws, "")[0] is False
        (ws / "INVESTIGACION.md").write_text(GOOD, "utf-8")
        items = [{"name": f"e{i}", "dir": "01_x", "hint": "Usa la palabra const."} for i in range(3)]
        (ws / "info.json").write_text(json.dumps({"exercises": items}), "utf-8")
        (ws / "jslings.js").write_text(RUNNER, "utf-8")
        for k, v in (("exercises", 1), ("solutions", 2)):
            (ws / k / "01_x").mkdir(parents=True)
            for i in range(3):
                (ws / k / "01_x" / f"e{i}.js").write_text(f"require('assert').equal({v}, 2);\n", "utf-8")
        assert g_rustlings(ws, "")[:2] == (True, False), g_rustlings(ws, "")
        (ws / "INVESTIGACION.md").write_text(GOOD.replace("## Versión", "- **Versión**: ").replace("## Temas", "### 3. Temas"), "utf-8")
        assert g_rustlings(ws, "")[0], g_rustlings(ws, "")
        for a, b in ((VERSION, "5.6.1"), ("`dir`", "`path`"), ("// TODO:", "// I AM NOT DONE"), ("`run`", "`rustlings watch`"), ("24_async", "24_magia"), ("https://x.dev/a", "https://x.dev/no-existe")):
            (ws / "INVESTIGACION.md").write_text(GOOD.replace(a, b), "utf-8")
            assert g_rustlings(ws, "")[:2] == (False, True), (a, g_rustlings(ws, ""))
        (ws / "INVESTIGACION.md").write_text(GOOD, "utf-8")
        shutil.copyfile(ws / "solutions/01_x/e1.js", ws / "exercises/01_x/e1.js")
        assert "e1 pasa sin resolver" in g_rustlings(ws, "")[2]
    print("corrector OK")


if __name__ == "__main__":
    c.make, c.CASES, c.selftest, c.MINUTES = make, CASES, selftest, {"rustlings": 25}
    c.main()

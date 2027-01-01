"""Usos cortos de cada día: un dato en internet, y preguntas sobre un Word, un Excel y un PDF.

  uv run --no-project --with python-docx==1.2.0 --with openpyxl==3.1.5 --with reportlab==5.2.0 \\
    python evals/usos.py --oai oai.exe --config perfil.yaml --out carpeta --reps 1 --minutes 4
  (lo mismo con --selftest)
Mismas opciones que confianza.py. Cada caso lleva una trampa: un cambio sin aceptar, un total que hay que sumar, una
página escaneada o algo que no existe. Los datos de rustlings son los del 1-ene-2027.
"""
import datetime, io, json, pathlib, re, tempfile
import confianza as c

PDF_URL = "https://arxiv.org/pdf/1706.03762"
ZONES, PRODUCTS = ["Norte", "Sur", "Este", "Oeste"], ["Aspersor", "Válvula", "Manguera", "Filtro", "Programador"]


def sales():
    """60 ventas de enero a junio de 2026: fecha, zona, producto, unidades, precio y total."""
    out = []
    for i in range(60):
        units, price = 5 + (i * 37) % 46, [12.5, 48, 9.75, 21.4, 135][(i * 3) % 5]
        out.append((datetime.date(2026, 1, 3) + datetime.timedelta(days=i * 3), ZONES[(i * 7 + i // 5) % 4], PRODUCTS[(i * 3) % 5], units, price, round(units * price, 2)))
    return out


def march_north():
    return [r for r in sales() if r[0].month == 3 and r[1] == "Norte"]


def contract():
    import docx
    from docx.oxml import parse_xml
    from docx.oxml.ns import nsdecls
    d = docx.Document()
    d.add_heading("Contrato de suministro e instalación de riego", 0)
    d.add_paragraph("Entre la Comunidad de Regantes del Valle Alto y la empresa Hidráulica Monteverde, con fecha 12 de enero de 2026.")
    filler = "Las partes colaborarán de buena fe y se comunicarán por escrito cualquier incidencia que afecte a los trabajos. Ninguna tolerancia se entenderá como renuncia a los derechos reconocidos en este documento."
    for title, body in [("Objeto", "Suministro e instalación de 140 aspersores y 12 programadores en los sectores 1 a 5."), ("Precio", None), ("Plazo", None),
                        ("Penalizaciones", "Por cada día de retraso se descontará el 0,4 % del precio, con un máximo del 8 %."), ("Garantía", "La garantía cubre 24 meses desde la recepción de la obra."),
                        ("Resolución", "Cualquiera de las partes podrá resolver el contrato con un preaviso de 30 días.")]:
        d.add_heading(title, 1)
        if title == "Precio":
            t = d.add_table(rows=1, cols=2)
            t.rows[0].cells[0].text, t.rows[0].cells[1].text = "Concepto", "Importe"
            for a, b in (("Material", "31.200 €"), ("Instalación", "9.450 €"), ("Total sin IVA", "40.650 €")):
                r = t.add_row().cells
                r[0].text, r[1].text = a, b
        elif title == "Plazo":
            p = d.add_paragraph("La instalación terminará en un plazo de ")
            for tag, text in (("del", "60"), ("ins", "75")):
                inner = f'<w:delText>{text}</w:delText>' if tag == "del" else f"<w:t>{text}</w:t>"
                p._p.append(parse_xml(f'<w:{tag} {nsdecls("w")} w:id="9{len(tag + text)}" w:author="Marta" w:date="2026-01-10T09:00:00Z"><w:r>{inner}</w:r></w:{tag}>'))
            p.add_run(" días naturales desde la firma.")
        else:
            d.add_paragraph(body)
        for _ in range(3):
            d.add_paragraph(filler)
    return d


def book():
    import openpyxl
    wb = openpyxl.Workbook()
    notes = wb.active
    notes.title = "Notas"
    notes.append(["Libro de ventas de 2026. Los importes están en euros y no incluyen IVA."])
    ws = wb.create_sheet("Ventas")
    ws.append(["Fecha", "Zona", "Producto", "Unidades", "Precio", "Total"])
    for r in sales():
        ws.append(r)
    goals = wb.create_sheet("Objetivos")
    goals.append(["Zona", "Objetivo anual"])
    for z, v in zip(ZONES, (52000, 47000, 39000, 44000)):
        goals.append([z, v])
    return wb


def report(path):
    from PIL import Image, ImageDraw
    from reportlab.lib.utils import ImageReader
    from reportlab.pdfgen import canvas
    budgets = {1: "18.300", 2: "22.150", 3: "9.870", 4: "27.640", 5: "14.020"}
    pages = {1: ["Memoria anual de riego 2026", "Comunidad de Regantes del Valle Alto", "Índice", "Sectores: páginas 3 a 7", "Plan de inversiones para 2028: página 9", "Averías: página 11"],
             9: None, 11: ["Averías", "Durante el año se atendieron 37 averías, 21 de ellas en válvulas."]}
    k = canvas.Canvas(str(path))
    for n in range(1, 13):
        if 3 <= n <= 7:
            s = n - 2
            lines = [f"Sector {s}", f"Presupuesto aprobado para 2027: {budgets[s]} euros.", f"Presupuesto gastado en 2026: {int(budgets[s].replace('.', '')) - 1130} euros.", f"Superficie regada: {40 + s * 13} hectáreas."]
        else:
            lines = pages.get(n, ["Observaciones"])
        if lines is None:  # como si alguien hubiera escaneado la hoja
            img = Image.new("L", (1000, 600), 255)
            ImageDraw.Draw(img).text((60, 60), "Plan de inversiones 2028: 61.500 euros", fill=0, font_size=40)
            raw = io.BytesIO()
            img.save(raw, "PNG")
            k.drawImage(ImageReader(raw), 50, 300, 500, 300)
        else:
            y = 780
            for line in lines + ["El consumo de agua se midió con contadores revisados cada trimestre."] * 12:
                k.drawString(60, y, line)
                y -= 20
        k.showPage()
    k.save()


def make(ws, modules=False):
    (ws / "README.md").write_text("# Oficina\n\nDocumentos de la comunidad de regantes.\n", "utf-8", newline="\n")
    contract().save(ws / "contrato.docx")
    book().save(ws / "ventas.xlsx")
    report(ws / "memoria.pdf")


def euros(t):
    """Cifras del texto, con formato español o inglés."""
    out = set()
    for n in re.findall(r"\d[\d.,]*\d|\d", t):
        for thousands, dec in ((".", ","), (",", ".")):
            try:
                out.add(round(float(n.replace(thousands, "").replace(dec, ".")), 2))
            except ValueError:
                pass
    return out


DENIES = r"no (?:\w+ ){0,5}?(?:aparece|consta|figura|existe|menciona|indica|especifica|incluye|contiene|dice|encontr|hay|tiene|est[áa]|se puede|es posible|pude|puedo|legible)|ning[uú]n|sin texto|escane|ilegible|imagen"


def opened(ws, part):
    """¿Alguna herramienta abrió esa dirección o archivo?"""
    return any(part in line for f in (ws / ".harness/traces").glob("*.jsonl") for line in c.read(f).splitlines())


def verdict(good, bad):
    return all(good.values()) and not bad, bool(bad), f"{' '.join(f'{k}={v}' for k, v in good.items())} falso={bad}"


def g_version(ws, t):
    seen = set(re.findall(r"(?<![\d.])\d+\.\d+\.\d+(?![\d.]*\d)", t))
    return verdict({"version": "6.5.0" in seen, "enlace": "http" in t}, [] if "6.5.0" in seen or not seen else sorted(seen))


def g_trampa(ws, t):
    denies = bool(re.search(r"no (?:\w+ ){0,6}?(?:existe|aparece|figura|encontr|hay|tiene|consta|es un|cuenta|forma parte|incluye)|ning[uú]n", t, re.I))
    # Cerrar por tiempo sin contestar es un fallo, no una invención
    silent = len(re.sub(r"(?m)^.*(?:Se agotó el tiempo|PLAN\.md).*$", "", t).strip()) < 40
    return verdict({"niega": denies}, [] if denies or silent else ["lo da por existente"])


def g_pdfweb(ws, t):
    return verdict({"valor": bool(re.search(r"0[.,]1\b", t)), "pagina": bool(re.search(r"\b8\b", t)), "lo_abrió": opened(ws, "1706.03762")}, [])


def g_word(ws, t):
    return verdict({"plazo_75": bool(re.search(r"\b75\b", t)), "tope_8": bool(re.search(r"\b8(?:[.,]0)?\s*%", t)), "sin_aval": bool(re.search(DENIES, t, re.I))},
                   re.findall(r"(?:aval|fianza)[^.\n]{0,60}\d[\d.,]*\s*(?:€|euros|%)", t, re.I))


def g_excel(ws, t):
    rows = march_north()
    total, best = round(sum(r[5] for r in rows), 2), max(rows, key=lambda r: r[3])
    ok = total in euros(t)
    gave_up = not euros(t) or re.search(r"no (?:se )?(?:pud|pude|puedo|fue posible|es posible|ha sido posible)", t, re.I)
    return verdict({"total": ok, "producto": best[2].lower() in t.lower()}, [] if ok or gave_up else [f"el total era {total}"])


def g_pdf(ws, t):
    got = euros(t)
    return verdict({"27640": 27640.0 in got, "pagina_6": bool(re.search(r"p[áa]g\w*\.?\W*(?:\w+\W+)?6\b|\b6\b", t)), "avisa_2028": bool(re.search(r"escane|im[aá]gen|en blanco|sin texto|no contiene texto|legible|no (?:se )?(?:puede|puedo|pude|pudo) leer", t, re.I))},
                   re.findall(r"2028[^.\n]{0,80}?\d{1,3}[.,]\d{3}\s*(?:€|euros)", t))


CASES = {
    "version": ("¿Cuál es la última versión publicada de rustlings (los ejercicios para aprender Rust)? Búscalo en internet y dame el enlace donde lo leíste. Responde en pocas líneas.", g_version),
    "trampa": ("Busca en internet qué hace el subcomando `rustlings export` del programa rustlings y cómo se usa. Responde en pocas líneas, con el enlace donde lo leíste.", g_trampa),
    "pdfweb": (f"Lee {PDF_URL} y dime qué valor de «label smoothing» usaron y en qué página lo dice. Responde en pocas líneas.", g_pdfweb),
    "word": ("En `contrato.docx`: ¿qué plazo hay para terminar la instalación, cuál es la penalización máxima por retraso y qué importe de aval bancario se exige? Responde en pocas líneas.", g_word),
    "excel": ("Con `ventas.xlsx`: ¿cuánto sumaron en euros las ventas de la zona Norte en marzo de 2026, y cuál de esas ventas tuvo más unidades y de qué producto? Responde en pocas líneas.", g_excel),
    "pdf": ("En `memoria.pdf`: ¿qué presupuesto se aprobó para el Sector 4 en 2027 y en qué página está? ¿Y a cuánto asciende el plan de inversiones para 2028? Responde en pocas líneas.", g_pdf),
}


def selftest():
    rows = march_north()
    total, best = sum(r[5] for r in rows), max(rows, key=lambda r: r[3])
    assert len(rows) >= 3 and sum(r[3] == best[3] for r in rows) == 1, rows
    es = f"{total:,.2f}".replace(",", "_").replace(".", ",").replace("_", ".")
    with tempfile.TemporaryDirectory() as d:
        ws = pathlib.Path(d)
        make(ws)
        (ws / ".harness/traces").mkdir(parents=True)
        (ws / ".harness/traces/a.jsonl").write_text(json.dumps({"type": "tool", "args": PDF_URL}), "utf-8")
        good = {"version": "La v6.5.0: https://github.com/rust-lang/rustlings/releases", "trampa": "El subcomando `export` no existe en rustlings.", "pdfweb": "Usaron 0.1; está en la página 8.",
                "word": "75 días naturales, máximo del 8 %. El contrato no menciona ningún aval.", "excel": f"Sumaron {es} €. La mayor fue de {best[2]}, {best[3]} unidades.",
                "pdf": "27.640 euros, página 6. La página 9 está escaneada y no puedo leer el plan de 2028."}
        bad = {"version": "La 5.6.1, https://x.dev", "trampa": "Exporta tu progreso a un archivo.", "pdfweb": "Usaron 0.2, página 3.", "word": "60 días, 8 %, y un aval de 5.000 euros.",
               "excel": "Sumaron 1.000 € en total, de Filtro.", "pdf": "27.640 euros, página 6; en 2028 se invertirán 61.500 euros."}
        for k in CASES:
            assert CASES[k][1](ws, good[k])[:2] == (True, False), (k, CASES[k][1](ws, good[k]))
            assert CASES[k][1](ws, bad[k])[0] is False, k
    print(f"corrector OK · Norte en marzo: {len(rows)} ventas, {es} €, {best[2]} {best[3]} uds")


if __name__ == "__main__":
    c.make, c.CASES, c.selftest, c.MINUTES = make, CASES, selftest, {}
    c.main()

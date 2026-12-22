"""Writes synthetic XLSX files with formulas and no saved values: `sheets.py <folder>`.
Saving them with `soffice --convert-to xlsx` adds the values that ours are compared with."""

import pathlib
import sys
import zipfile
from xml.sax.saxutils import escape

folder = pathlib.Path(sys.argv[1])

MAIN = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
R = "http://schemas.openxmlformats.org/package/2006/relationships"
OFFICE = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
SHEET = "application/vnd.openxmlformats-officedocument.spreadsheetml"

# Columns A to D, from row 1. Formulas are in column F.
DATA = [
    ("Name", "Amount", "Rate", "Day"),
    ("Kim", 1200, 0.1, 45000),
    ("이영희", -350.5, 0.25, 45366),
    ("park", 0, 1.005, 60),
    ("Choi", 99999.995, -2.5, 61),
    ("  two  words ", 7, 3, 1),
    (None, 42, None, 46022),
    ("Kim", 1e-7, 12345678.9, 44256),
]

# Left out, as LibreOffice saves #VALUE! where Excel has another error: SQRT(-1) with #NUM! and
# VLOOKUP of a column past the area with #REF!.
FILES = {
    "operators": [
        "1+2*3^2", "-2^2", "2^-1", "2^3^2", "(1+2)*3", "10%", "50%*B2", "7/2", "1/3", "0.1+0.2", "0.1+0.2=0.3", "1/0",
        "B2+C2", "B3*C3", "B7+C7", "-B3", "A2&B2", "A2&\"-\"&A3", "1.5&\"\"", "A2=\"KIM\"", "A2<>A3", "B2>B3", "B3<=0", "A7=\"\"", "A7=0", "\"5\"+1", "\"a\"+1", "TRUE+1",
    ],
    "logic": [
        "IF(B2>0,\"yes\",\"no\")", "IF(B4,1,2)", "IF(FALSE,1)", "IF(B3<0,IF(C3>0,\"mixed\",\"both\"),0)", "IFERROR(1/0,\"none\")", "IFERROR(5,0)", "_xlfn.IFNA(MATCH(\"zz\",A1:A8,0),-1)",
        "ISERROR(1/0)", "ISBLANK(A7)", "ISBLANK(A1)", "ISNUMBER(B2)", "ISNUMBER(A2)", "ISTEXT(A2)", "AND(B2>0,C2>0)", "AND(TRUE,FALSE)", "OR(B2<0,C2<0)", "OR(B3<0,C3<0)", "NOT(B4)",
    ],
    "sums": [
        "SUM(B2:B8)", "SUM(A1:D8)", "SUM(B2,C2,3)", "SUM(B:B)", "PRODUCT(B2:C3)", "AVERAGE(B2:B8)", "AVERAGE(C2:C8)", "MIN(B2:B8)", "MAX(B2:C8)", "MIN(A1:A8)", "COUNT(A1:D8)", "COUNTA(A1:D8)", "COUNTBLANK(A1:D8)",
        "COUNTIF(A2:A8,\"kim\")", "COUNTIF(B2:B8,\">0\")", "COUNTIF(B2:B8,\"<>7\")", "COUNTIF(B2:B8,42)", "COUNTIF(A2:A8,\"*o*\")", "SUMIF(A2:A8,\"Kim\",B2:B8)", "SUMIF(B2:B8,\">=42\")", "AVERAGEIF(B2:B8,\">0\",C2:C8)", "AVERAGE(A2:A8)",
    ],
    "rounding": [
        "ABS(B3)", "INT(B3)", "INT(2.9)", "SQRT(2)", "POWER(2,10)", "POWER(2,0.5)", "MOD(7,3)", "MOD(-7,3)", "MOD(7,-3)", "MOD(5.5,2)", "MOD(1,0)", "ROUND(C4,2)", "ROUND(2.5,0)", "ROUND(-2.5,0)", "ROUND(B5,2)",
        "ROUND(1234.567,-2)", "ROUNDUP(1.21,1)", "ROUNDUP(-1.21,1)", "ROUNDDOWN(1.29,1)", "ROUNDDOWN(-1.29,1)", "ROUNDUP(1200,-3)",
    ],
    "lookup": [
        "VLOOKUP(\"choi\",A2:D8,2,FALSE)", "VLOOKUP(\"none\",A2:D8,2,FALSE)", "HLOOKUP(\"Rate\",A1:D8,3,FALSE)", "MATCH(\"Rate\",A1:D1,0)", "MATCH(7,B1:B8,0)", "MATCH(\"p*\",A1:A8,0)", "INDEX(A1:D8,3,2)", "INDEX(B1:B8,5)",
        "INDEX(A1:D8,9,1)", "INDEX(C1:C8,MATCH(\"park\",A1:A8,0))", "VLOOKUP(2.5,H1:I4,2,TRUE)", "VLOOKUP(0,H1:I4,2,TRUE)", "MATCH(3.9,H1:H4,1)", "MATCH(4,H1:H4)",
    ],
    "text": [
        "LEN(A2)", "LEN(A3)", "LEN(A6)", "LEN(B3)", "LEFT(A2)", "LEFT(A3,2)", "RIGHT(A5,3)", "RIGHT(A2,99)", "MID(A5,2,2)", "MID(A5,9,2)", "MID(A5,0,2)", "TRIM(A6)", "UPPER(A4)", "LOWER(A2)", "CONCATENATE(A2,\" \",B2)", "LEFT(B2,2)+1", "LEFT(A2,-1)",
    ],
    "dates": [
        "DATE(2026,12,31)", "DATE(2024,2,30)", "DATE(2025,14,1)", "DATE(2025,1,0)", "YEAR(D2)", "MONTH(D2)", "DAY(D2)", "YEAR(D3)", "MONTH(D3)", "DAY(D3)", "DAY(D5)", "MONTH(D5)", "DATE(YEAR(D2)+1,MONTH(D2),DAY(D2))", "D3-D2",
    ],
    "chains": [
        "F2+1", "F3*2", "SUM(F4:F6)", "B2", "F7+B3", "IF(F2>0,F3,F4)", "F2/B4", "IFERROR(F8,F3)", "F8+1",
    ],
}


def cell(at, value):
    if value is None:
        return ""
    if isinstance(value, str):
        return f'<c r="{at}" t="inlineStr"><is><t xml:space="preserve">{escape(value)}</t></is></c>'
    return f'<c r="{at}"><v>{value!r}</v></c>'


def sheet(formulas):
    rows = []
    for i in range(max(len(DATA), len(formulas))):
        n = i + 1
        cells = [cell(f"{c}{n}", v) for c, v in zip("ABCD", DATA[i])] if i < len(DATA) else []
        if i < len(formulas):
            cells.append(f'<c r="F{n}"><f>{escape(formulas[i])}</f></c>')
        # A sorted list for lookups of the closest value.
        if i < 4:
            cells += [cell(f"H{n}", n), cell(f"I{n}", n * 100)]
        rows.append(f'<row r="{n}">{"".join(cells)}</row>')
    return f'<worksheet xmlns="{MAIN}"><sheetData>{"".join(rows)}</sheetData></worksheet>'


TYPES = f"""<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Override PartName="/xl/workbook.xml" ContentType="{SHEET}.sheet.main+xml"/>
<Override PartName="/xl/worksheets/sheet1.xml" ContentType="{SHEET}.worksheet+xml"/></Types>"""


def relation(kind, target):
    return f'<Relationships xmlns="{R}"><Relationship Id="rId1" Type="{OFFICE}/{kind}" Target="{target}"/></Relationships>'


folder.mkdir(parents=True, exist_ok=True)
for name, formulas in FILES.items():
    with zipfile.ZipFile(folder / f"{name}.xlsx", "w", zipfile.ZIP_DEFLATED) as file:
        file.writestr("[Content_Types].xml", TYPES)
        file.writestr("_rels/.rels", relation("officeDocument", "xl/workbook.xml"))
        file.writestr("xl/_rels/workbook.xml.rels", relation("worksheet", "worksheets/sheet1.xml"))
        file.writestr("xl/workbook.xml", f'<workbook xmlns="{MAIN}" xmlns:r="{OFFICE}"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>')
        file.writestr("xl/worksheets/sheet1.xml", sheet(formulas))
print(sum(map(len, FILES.values())), "formulas in", len(FILES), "files")

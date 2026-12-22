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
# VLOOKUP of a column past the area with #REF!. It also counts truth values in cells with COUNT, and
# rounds before INT(4.35*100), for which the value of Excel is not known here.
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


def numbered(first, count, line):
    return [line(n) for n in range(first, first + count)]


NAMES = ("Kim", "이영희", "park", "Choi", "박민수")
TEAMS = ("Sales", "개발부", "Support")

# Whole workbooks: the rows of each sheet from A1. Text that starts with `=` is a formula.
BOOKS = {
    "invoice": {"Invoice": [("Item", "Qty", "Price", "Total")] + numbered(2, 12, lambda n: (f"Item {n}", n * 3 % 7, n * 1250.5, f"=B{n}*C{n}")) + [("Sum", None, None, "=SUM(D2:D13)"), ("VAT", None, 0.1, "=ROUND(D14*C15,0)"), ("Total", None, None, "=D14+D15")]},
    "payroll": {"급여": [("이름", "기본급", "세율", "세금", "실수령액")] + numbered(2, 10, lambda n: (NAMES[n % 5], 2500000 + n * 123456, 0.033, f"=ROUNDDOWN(B{n}*C{n},-1)", f"=B{n}-D{n}")) + [("합계", "=SUM(B2:B11)", None, "=SUM(D2:D11)", "=SUM(E2:E11)")]},
    "grades": {"Grades": [("Name", "Score", "Grade")] + numbered(2, 15, lambda n: (NAMES[n % 5], n * 37 % 101, f'=IF(B{n}>=90,"A",IF(B{n}>=80,"B",IF(B{n}>=70,"C","F")))')) + [("A", '=COUNTIF(C2:C16,"A")'), ("F", '=COUNTIF(C2:C16,"F")'), ("Mean", "=AVERAGE(B2:B16)")]},
    "loan": {"Loan": [("Rate", 0.045), ("Months", 24), ("Amount", 30000000), ("Payment", "=B3*(B1/12)/(1-(1+B1/12)^-B2)"), ("Month", "Interest", "Principal", "Left"), (0, None, None, "=B3")] + numbered(7, 24, lambda n: (n - 6, f"=D{n - 1}*$B$1/12", f"=$B$4-B{n}", f"=ROUND(D{n - 1}-C{n},2)"))},
    "compound": {"Growth": [("Year", "Value"), (0, 1000)] + numbered(3, 30, lambda n: (f"=A{n - 1}+1", f"=B{n - 1}*1.07"))},
    "fibonacci": {"Sheet1": [(1,), (1,)] + numbered(3, 70, lambda n: (f"=A{n - 1}+A{n - 2}",))},
    "running-total": {"Sheet1": numbered(1, 40, lambda n: (n * 1.1, f"=SUM(A$1:A{n})", f"=B{n}/SUM(A:A)"))},
    "multiplication": {"Sheet1": [(None, *range(1, 10))] + numbered(2, 9, lambda n: (n - 1, *(f"=$A{n}*{c}$1" for c in "BCDEFGHIJ")))},
    "two-sheets": {"Data": numbered(1, 10, lambda n: (n, n * n)), "Summary": [("=SUM(Data!B1:B10)",), ("=Data!A3+Data!B4",), ("=A1/A2",), ("=AVERAGE(Data!A:A)",)]},
    "quoted-sheets": {"2026 매출": [(100,), (200,)], "It's": [(3,)], "합계": [("='2026 매출'!A1+'2026 매출'!A2",), ("='It''s'!A1*2",), ("=SUM('2026 매출'!A1:A2)*'It''s'!A1",)]},
    "sheets-both-ways": {"One": [(5,), ("=Two!A1+1",), ("=Two!A2*2",)], "Two": [("=One!A1*10",), ("=One!A2+One!A1",)]},
    "price-lookup": {"Prices": [("Code", "Name", "Price")] + numbered(2, 8, lambda n: (f"P{n:03}", f"품목 {n}", n * 990)), "Orders": numbered(1, 10, lambda n: (f"P{n % 9 + 1:03}", n, f"=IFERROR(VLOOKUP(A{n},Prices!A:C,3,FALSE)*B{n},0)", f'=IFERROR(INDEX(Prices!B:B,MATCH(A{n},Prices!A:A,0)),"없음")'))},
    "tax-brackets": {"Brackets": [(0, 0.06), (14000000, 0.15), (50000000, 0.24), (88000000, 0.35)], "Tax": numbered(1, 12, lambda n: (n * 9000000, f"=VLOOKUP(A{n},Brackets!A1:B4,2,TRUE)", f"=A{n}*B{n}", f"=MATCH(A{n},Brackets!A1:A4,1)"))},
    "sum-by-team": {"Sheet1": numbered(1, 20, lambda n: (TEAMS[n % 3], n * 1000 - 7000)) + [(t, f"=SUMIF(A1:A20,A{21 + i},B1:B20)", f"=COUNTIF(A1:A20,A{21 + i})", f"=AVERAGEIF(A1:A20,A{21 + i},B1:B20)") for i, t in enumerate(TEAMS)]},
    "text-parts": {"Sheet1": numbered(1, 10, lambda n: (f" {NAMES[n % 5]}-{n:03} ", f"=TRIM(A{n})", f"=RIGHT(B{n},3)", f"=LEFT(B{n},LEN(B{n})-4)", f'=UPPER(D{n})&"/"&C{n}', f"=C{n}+0"))},
    "calendar": {"Sheet1": numbered(1, 36, lambda n: (f"=DATE(2023,{n},1)", f"=DAY(DATE(YEAR(A{n}),MONTH(A{n})+1,0))", f"=YEAR(A{n})*100+MONTH(A{n})"))},
    "leap-years": {"Sheet1": numbered(1, 12, lambda n: (1892 + n * 12 + n % 2, f"=IF(OR(MOD(A{n},400)=0,AND(MOD(A{n},4)=0,MOD(A{n},100)<>0)),29,28)", f"=DAY(DATE(A{n},3,0))=B{n}"))},
    "dates-from-1904": {"Sheet1": [(43538,), ("=YEAR(A1)",), ("=MONTH(A1)",), ("=DAY(A1)",), ("=DATE(2026,1,1)-A1",)]},
    "errors-spread": {"Sheet1": [(0, "=1/A1", "=B1+1", '=IFERROR(C1,"none")'), ('=MATCH("x",A1:A1,0)', "=A2&1", "=ISERROR(B2)", "=_xlfn.IFNA(A2,7)"), ("=SUM(B1:B1)", "=IF(A1=0,5,B1)", "=COUNT(A1:B2)", "=AND(A1=0,TRUE)")]},
    "blank-cells": {"Sheet1": [(None, "=A1+1", '=A1=""', "=A1=0"), (None, '=A2&"x"', "=ISBLANK(A2)", "=LEN(A2)"), ("", "=ISBLANK(A3)", "=COUNTA(A1:A3)", "=COUNTBLANK(A1:A3)")]},
    "precision": {"Sheet1": [("=0.1+0.2-0.3",), ("=1-0.9-0.1",), ("=4.35*100",), ("=ROUND(1.005,2)",), ("=1E+15+0.3",), ("=1/3*3=1",), ("=22/7",), ("=2^0.5*2^0.5=2",), ("=1E-300*1E-300",)]},
    "budget": {f"{m}월": [("Rent", 900000), ("Food", 400000 + m * 13500), ("합계", "=SUM(B1:B2)")] for m in range(1, 7)} | {"연간": [(f"{m}월", f"='{m}월'!B3", f"=B{m}/B$7") for m in range(1, 7)] + [("합계", "=SUM(B1:B6)"), ("최대", "=MAX(B1:B6)"), ("최소", "=MIN(B1:B6)")]},
}


def cell(at, value):
    if value is None:
        return ""
    if isinstance(value, str) and value.startswith("="):
        return f'<c r="{at}"><f>{escape(value[1:])}</f></c>'
    if isinstance(value, str):
        return f'<c r="{at}" t="inlineStr"><is><t xml:space="preserve">{escape(value)}</t></is></c>'
    return f'<c r="{at}"><v>{value!r}</v></c>'


def with_data(formulas):
    """The formulas beside the data, and a sorted list for lookups of the closest value."""
    rows = []
    for i in range(max(len(DATA), len(formulas))):
        data = DATA[i] if i < len(DATA) else (None,) * 4
        formula = f"={formulas[i]}" if i < len(formulas) else None
        rows.append((*data, None, formula, None, *((i + 1, (i + 1) * 100) if i < 4 else ())))
    return rows


def sheet(rows):
    lines = []
    for n, values in enumerate(rows, 1):
        cells = "".join(cell(f"{chr(65 + i)}{n}", v) for i, v in enumerate(values))
        lines.append(f'<row r="{n}">{cells}</row>')
    return f'<worksheet xmlns="{MAIN}"><sheetData>{"".join(lines)}</sheetData></worksheet>'


def types(count):
    sheets = "".join(f'<Override PartName="/xl/worksheets/sheet{i}.xml" ContentType="{SHEET}.worksheet+xml"/>' for i in range(1, count + 1))
    return f"""<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Override PartName="/xl/workbook.xml" ContentType="{SHEET}.sheet.main+xml"/>{sheets}</Types>"""


def relations(kind, targets):
    each = "".join(f'<Relationship Id="rId{i}" Type="{OFFICE}/{kind}" Target="{t}"/>' for i, t in enumerate(targets, 1))
    return f'<Relationships xmlns="{R}">{each}</Relationships>'


folder.mkdir(parents=True, exist_ok=True)
books = {name: {"Sheet1": with_data(formulas)} for name, formulas in FILES.items()} | BOOKS
for name, sheets in books.items():
    with zipfile.ZipFile(folder / f"{name}.xlsx", "w", zipfile.ZIP_DEFLATED) as file:
        file.writestr("[Content_Types].xml", types(len(sheets)))
        file.writestr("_rels/.rels", relations("officeDocument", ["xl/workbook.xml"]))
        file.writestr("xl/_rels/workbook.xml.rels", relations("worksheet", [f"worksheets/sheet{i}.xml" for i in range(1, len(sheets) + 1)]))
        titles = "".join(f'<sheet name="{escape(t)}" sheetId="{i}" r:id="rId{i}"/>' for i, t in enumerate(sheets, 1))
        properties = '<workbookPr date1904="1"/>' if name == "dates-from-1904" else ""
        file.writestr("xl/workbook.xml", f'<workbook xmlns="{MAIN}" xmlns:r="{OFFICE}">{properties}<sheets>{titles}</sheets></workbook>')
        for i, rows in enumerate(sheets.values(), 1):
            file.writestr(f"xl/worksheets/sheet{i}.xml", sheet(rows))
values = [v for sheets in books.values() for rows in sheets.values() for row in rows for v in row]
print(sum(isinstance(v, str) and v.startswith("=") for v in values), "formulas in", len(books), "files")

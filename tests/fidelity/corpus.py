"""Writes synthetic DOCX files, each about one thing that layout has to get right:
`corpus.py <folder> <Korean font>`. Turn them into reference PDFs with `soffice --convert-to pdf`."""

import pathlib
import struct
import sys
import zipfile
import zlib

folder, korean_font = pathlib.Path(sys.argv[1]), sys.argv[2]

W = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
R = "http://schemas.openxmlformats.org/package/2006/relationships"
OFFICE = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
WORD = "application/vnd.openxmlformats-officedocument.wordprocessingml"

LATIN = (
    "The committee reviewed the annual report and agreed that the figures for the third quarter "
    "were better than expected, although several departments still have to send their details. "
)
KOREAN = (
    "위원회는 연간 보고서를 검토하고 3분기 실적이 예상보다 좋았다는 데 동의하였으나, "
    "일부 부서는 아직 세부 자료를 제출하지 않았으므로 다음 회의에서 다시 논의하기로 하였다. "
)
MIXED = "2026년 매출은 1,234억 원(전년 대비 +12.5%)이며 Cloud 사업부의 ARR은 USD 45M입니다. "

A4 = '<w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/>'
WIDE = '<w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/><w:pgMar w:top="1000" w:right="1200" w:bottom="1000" w:left="1200"/>'
LETTER = '<w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/>'
NARROW = '<w:pgSz w:w="8391" w:h="11906"/><w:pgMar w:top="720" w:right="720" w:bottom="720" w:left="720"/>'

TAB = "<w:r><w:tab/></w:r>"


def r(text, props=""):
    return f'<w:r><w:rPr>{props}</w:rPr><w:t xml:space="preserve">{text}</w:t></w:r>'


def p(content, props=""):
    # LibreOffice adds an empty line when a mark hangs over the edge and only a space follows.
    runs = content if content.startswith("<") or not content else r(content.rstrip())
    return f"<w:p><w:pPr>{props}</w:pPr>{runs}</w:p>"


def font(name):
    return f'<w:rFonts w:ascii="{name}" w:hAnsi="{name}" w:cs="{name}"/>'


def size(points):
    return f'<w:sz w:val="{round(points * 2)}"/>'


def cell(content, width, props=""):
    blocks = content if content.startswith("<w:p>") else p(content)
    return f'<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/>{props}</w:tcPr>{blocks}</w:tc>'


def row(cells, props=""):
    return f"<w:tr><w:trPr>{props}</w:trPr>{''.join(cells)}</w:tr>"


def table(widths, rows):
    sides = ("top", "left", "bottom", "right", "insideH", "insideV")
    borders = "".join(f'<w:{s} w:val="single" w:sz="4" w:space="0" w:color="000000"/>' for s in sides)
    grid = "".join(f'<w:gridCol w:w="{w}"/>' for w in widths)
    return (
        f'<w:tbl><w:tblPr><w:tblW w:w="{sum(widths)}" w:type="dxa"/><w:tblBorders>{borders}</w:tblBorders>'
        f'<w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>{grid}</w:tblGrid>{"".join(rows)}</w:tbl>'
    )


def simple_table(widths, texts):
    return table(widths, [row([cell(t, w) for t, w in zip(line, widths)]) for line in texts])


def section(page, props=""):
    return f"<w:sectPr>{props}{page}</w:sectPr>"


def item(content, number, level=0, props=""):
    return p(content, f'<w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{number}"/></w:numPr>{props}')


PAGE_BREAK = '<w:p><w:r><w:br w:type="page"/></w:r></w:p>'
HEADER = "<w:tblHeader/>"
WHOLE = "<w:cantSplit/>"

def level(i, numbers, text, props=""):
    return (
        f'<w:lvl w:ilvl="{i}"><w:start w:val="1"/><w:numFmt w:val="{numbers}"/><w:lvlText w:val="{text}"/><w:lvlJc w:val="left"/>'
        f'<w:pPr><w:ind w:left="{720 * (i + 1)}" w:hanging="{360 + 180 * i}"/></w:pPr>{props}</w:lvl>'
    )


SYMBOL = '<w:rPr><w:rFonts w:ascii="Symbol" w:hAnsi="Symbol" w:hint="default"/></w:rPr>'
LISTS = (
    level(0, "decimal", "%1.") + level(1, "decimal", "%1.%2.") + level(2, "lowerRoman", "%3)"),
    level(0, "bullet", "\uf0b7", SYMBOL) + level(1, "bullet", "–"),
    level(0, "ganada", "%1.") + level(1, "decimalEnclosedCircle", "%2"),
)
NUMBERING = (
    f'<w:numbering xmlns:w="{W}">'
    + "".join(f'<w:abstractNum w:abstractNumId="{i}"><w:multiLevelType w:val="multilevel"/>{levels}</w:abstractNum>' for i, levels in enumerate(LISTS))
    + "".join(f'<w:num w:numId="{i + 1}"><w:abstractNumId w:val="{i}"/></w:num>' for i in range(len(LISTS)))
    + '<w:num w:numId="4"><w:abstractNumId w:val="0"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num></w:numbering>'
)

STYLES = f"""<w:styles xmlns:w="{W}"><w:docDefaults><w:rPrDefault><w:rPr>
<w:rFonts w:ascii="Arial" w:hAnsi="Arial" w:cs="Arial" w:eastAsia="{korean_font}"/><w:sz w:val="22"/>
</w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:after="160" w:line="259" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
<w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/>
<w:pPr><w:spacing w:before="360" w:after="80"/></w:pPr><w:rPr><w:b/><w:sz w:val="40"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Heading1"/>
<w:pPr><w:spacing w:before="160"/></w:pPr><w:rPr><w:color w:val="0F4761"/><w:sz w:val="32"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:basedOn w:val="Normal"/>
<w:pPr><w:ind w:left="720" w:right="720"/><w:jc w:val="center"/></w:pPr><w:rPr><w:i/></w:rPr></w:style>
<w:style w:type="table" w:styleId="Lines"><w:name w:val="Lines"/><w:pPr><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr>
<w:tblPr><w:tblBorders><w:top w:val="single" w:sz="12" w:space="0" w:color="315F97"/><w:bottom w:val="single" w:sz="12" w:space="0" w:color="315F97"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="A6A6A6"/></w:tblBorders>
<w:tblCellMar><w:top w:w="60" w:type="dxa"/><w:left w:w="140" w:type="dxa"/><w:bottom w:w="60" w:type="dxa"/><w:right w:w="140" w:type="dxa"/></w:tblCellMar></w:tblPr></w:style>
<w:style w:type="table" w:styleId="Design"><w:name w:val="Design"/><w:pPr><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:rPr><w:sz w:val="20"/></w:rPr>
<w:tblPr><w:tblStyleRowBandSize w:val="1"/><w:tblStyleColBandSize w:val="1"/><w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="8EAADB"/><w:left w:val="single" w:sz="4" w:space="0" w:color="8EAADB"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="8EAADB"/><w:right w:val="single" w:sz="4" w:space="0" w:color="8EAADB"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="8EAADB"/></w:tblBorders></w:tblPr>
<w:tblStylePr w:type="firstRow"><w:rPr><w:b/><w:color w:val="FFFFFF"/></w:rPr><w:tcPr><w:shd w:val="clear" w:color="auto" w:fill="2F5496"/></w:tcPr></w:tblStylePr>
<w:tblStylePr w:type="lastRow"><w:rPr><w:b/></w:rPr><w:tcPr><w:tcBorders><w:top w:val="single" w:sz="12" w:space="0" w:color="2F5496"/></w:tcBorders></w:tcPr></w:tblStylePr>
<w:tblStylePr w:type="firstCol"><w:rPr><w:b/></w:rPr></w:tblStylePr>
<w:tblStylePr w:type="band1Horz"><w:tcPr><w:shd w:val="clear" w:color="auto" w:fill="D9E2F3"/></w:tcPr></w:tblStylePr></w:style>
</w:styles>"""


def spacing(line, rule):
    return f'<w:spacing w:line="{line}" w:lineRule="{rule}"/>'


def jc(value):
    return f'<w:jc w:val="{value}"/>'


def paragraphs(text, count, props=""):
    return "".join(p(f"{i + 1}. {text * (1 + i % 3)}", props) for i in range(count))


def png(width, height):
    """A picture with a different color in each quarter."""
    colors = (b"\xc0\x20\x20", b"\x20\x80\x20", b"\x20\x40\xc0", b"\xe0\xc0\x20")
    line = lambda y: b"\0" + b"".join(colors[(2 * y // height) * 2 + 2 * x // width] for x in range(width))
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    head = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    data = zlib.compress(b"".join(line(y) for y in range(height)))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", data) + chunk(b"IEND", b"")


def offset(points):
    return f"<wp:posOffset>{points * 12700}</wp:posOffset>"


def floating(width, height, across, down, wrap, behind=0):
    """A picture next to the text. `across` and `down` tell what it is measured from and its place."""
    position = "".join(f'<wp:position{side} relativeFrom="{origin}">{place}</wp:position{side}>' for side, (origin, place) in (("H", across), ("V", down)))
    start = f'<wp:anchor behindDoc="{behind}" simplePos="0" relativeHeight="1" locked="0" layoutInCell="1" allowOverlap="1"'
    xml = picture(width, height).replace("<wp:inline", start).replace("</wp:inline>", "</wp:anchor>")
    xml = xml.replace("<wp:extent", f'<wp:simplePos x="0" y="0"/>{position}<wp:extent')
    return xml.replace("<wp:docPr", f"<wp:{wrap}/><wp:docPr")


def tight(floated, points):
    """Lets text follow an outline, its corners in 1/21600 of the picture."""
    corners = "".join(f'<wp:{"lineTo" if i else "start"} x="{x}" y="{y}"/>' for i, (x, y) in enumerate(points + points[:1]))
    kind = 'wp:wrapTight wrapText="bothSides"'
    return floated.replace(f"<{kind}/>", f'<{kind}><wp:wrapPolygon edited="1">{corners}</wp:wrapPolygon></wp:wrapTight>')


def picture(width, height, crop=""):
    """A picture in the text, its size in points."""
    w, h = width * 12700, height * 12700
    draw = "http://schemas.openxmlformats.org/drawingml/2006"
    return (
        f'<w:r><w:drawing><wp:inline xmlns:wp="{draw}/wordprocessingDrawing" distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{w}" cy="{h}"/><wp:docPr id="1" name="Picture"/>'
        f'<a:graphic xmlns:a="{draw}/main"><a:graphicData uri="{draw}/picture"><pic:pic xmlns:pic="{draw}/picture"><pic:nvPicPr><pic:cNvPr id="1" name="Picture"/><pic:cNvPicPr/></pic:nvPicPr>'
        f'<pic:blipFill><a:blip xmlns:r="{OFFICE}" r:embed="image"/>{crop}<a:stretch><a:fillRect/></a:stretch></pic:blipFill>'
        f'<pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{w}" cy="{h}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>'
    )


def field(code):
    return f'<w:fldSimple w:instr=" {code} "><w:r><w:t>1</w:t></w:r></w:fldSimple>'


# Higher than the top margin, so that the text has to move down.
PAGE_HEADER = p("Quarterly report") + p("Finance department", jc("center")) + p("Draft", jc("right"))
PAGE_FOOTER = p(r("Page ") + field("PAGE") + r(" of ") + field("NUMPAGES"), jc("center"))
RUNNING = "".join(f'<w:{kind}Reference xmlns:r="{OFFICE}" w:type="default" r:id="{kind}"/>' for kind in ("header", "footer"))

FILES = {
    "headers": (paragraphs(LATIN, 40), RUNNING + A4),
    "headers-first-page": (paragraphs(KOREAN, 40), RUNNING + A4 + '<w:pgNumType w:fmt="lowerRoman" w:start="5"/><w:titlePg/>'),
    "latin": paragraphs(LATIN, 6),
    "latin-long": paragraphs(LATIN, 60),
    "korean": paragraphs(KOREAN, 6),
    "korean-long": paragraphs(KOREAN, 60),
    "mixed": paragraphs(MIXED, 12),
    "serif": p(r(LATIN * 3, font("Times New Roman"))) * 4,
    "mono": p(r(LATIN * 2, font("Courier New"))) * 4,
    "fonts-in-a-line": p(r("Arial, ", font("Arial")) + r("Times, ", font("Times New Roman")) + r("Courier, ", font("Courier New")) + r("한글")) * 8,
    "align-left": paragraphs(LATIN, 5, jc("left")),
    "align-center": paragraphs(LATIN, 5, jc("center")),
    "align-right": paragraphs(KOREAN, 5, jc("right")),
    "justify-latin": paragraphs(LATIN, 6, jc("both")),
    "justify-korean": paragraphs(KOREAN, 6, jc("both")),
    "sizes": "".join(p(r(f"{s} pt 가나다 text", size(s))) for s in (8, 9, 10, 10.5, 11, 12, 14, 18, 24, 36, 48)),
    "sizes-in-a-line": p(r("small ", size(8)) + r("large ", size(28)) + r("보통 크기") + r(LATIN)) * 5,
    "styles-of-text": p(r("bold ", "<w:b/>") + r("italic ", "<w:i/>") + r("both ", "<w:b/><w:i/>") + r("underline ", '<w:u w:val="single"/>') + r("strike ", "<w:strike/>") + r("red", '<w:color w:val="C00000"/>')) * 6,
    "bold-korean": p(r(KOREAN, "<w:b/>")) * 4,
    "headings": "".join(p(f"Heading {i}", '<w:pStyle w:val="Heading1"/>') + p(LATIN * 2) + p(f"제목 {i}", '<w:pStyle w:val="Heading2"/>') + p(KOREAN * 2) for i in range(1, 6)),
    "quote": p(LATIN) + p(LATIN, '<w:pStyle w:val="Quote"/>') + p(KOREAN, '<w:pStyle w:val="Quote"/>'),
    "line-spacing": "".join(p(LATIN * 2, spacing(line, "auto")) for line in (240, 276, 360, 480)),
    "line-spacing-korean": "".join(p(KOREAN * 2, spacing(line, "auto")) for line in (240, 276, 360, 480)),
    "line-exact": p(LATIN * 2, spacing(300, "exact")) + p(KOREAN * 2, spacing(400, "exact")),
    "line-at-least": p(LATIN * 2, spacing(200, "atLeast")) + p(KOREAN * 2, spacing(500, "atLeast")),
    "space-around": "".join(p(LATIN, f'<w:spacing w:before="{b}" w:after="{a}"/>') for b, a in ((0, 0), (240, 0), (0, 240), (240, 240), (600, 120))),
    "indents": p(LATIN * 2, '<w:ind w:left="720"/>') + p(LATIN * 2, '<w:ind w:left="720" w:right="1440"/>') + p(KOREAN * 2, '<w:ind w:firstLine="480"/>') + p(LATIN * 2, '<w:ind w:left="720" w:hanging="720"/>'),
    "tabs": p("<w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:tab/><w:t>가나</w:t><w:tab/><w:t>end</w:t></w:r>") * 6,
    "line-breaks": p("<w:r><w:t>first</w:t><w:br/><w:t>둘째 줄</w:t><w:br/><w:br/><w:t>fourth</w:t></w:r>") * 4,
    "empty-paragraphs": (p(LATIN) + p("") * 3) * 4,
    "long-words": p("Supercalifragilisticexpialidocious" * 6) + p("https://example.com/" + "path/" * 40) + p("가" * 200),
    "punctuation": p("“따옴표” (괄호), 「낫표」 그리고… 말줄임표! 물음표? 쉼표, 마침표. " * 10) + p("‘One’ — “two” – three; (four) [five]: six/seven. " * 8),
    "page-breaks": p(LATIN) + PAGE_BREAK + p(KOREAN) + PAGE_BREAK + p(MIXED),
    "keep-next": "".join(p(LATIN * (1 + i % 3)) + p(f"Section {i}", "<w:keepNext/>") + p(KOREAN * 2) for i in range(1, 25)),
    "keep-lines": "".join(p(LATIN * (2 + i % 4), "<w:keepLines/>") for i in range(24)),
    "keep-with-table": "".join(p(LATIN * (1 + i % 3)) + p(f"Table {i}", "<w:keepNext/>") + simple_table((3000, 6000), [("항목", "내용"), ("일정", MIXED)]) for i in range(1, 16)),
    "widows": "".join(p(LATIN * (1 + i % 3), '<w:widowControl w:val="0"/>') for i in range(40)),
    "page-break-before": p(LATIN) + p(KOREAN, "<w:pageBreakBefore/>") + p(MIXED, "<w:pageBreakBefore/>"),
    "letter-spacing": "".join(p(r((text * 3).rstrip(), f'<w:spacing w:val="{v}"/>')) for v in (-10, 20, 60) for text in (LATIN, KOREAN)),
    "character-width": "".join(p(r((text * 3).rstrip(), f'<w:w w:val="{v}"/>')) for v in (80, 90, 150) for text in (LATIN, KOREAN)),
    "superscripts": "".join(p(r(text) + r("12 가나", f'<w:vertAlign w:val="{v}"/>') + r(" " + text.rstrip())) for v in ("superscript", "subscript") for text in (LATIN, KOREAN, MIXED)) * 3,
    "pictures": p(LATIN) + p(picture(200, 100)) + p(r("Before ") + picture(40, 30) + r(" after")) + p(r("그림 ") + picture(60, 60, '<a:srcRect l="25000" t="10000" r="5000"/>') + r(" 다음")) + p(picture(300, 150), jc("center")) + p(picture(100, 50), spacing(360, "auto")) + p(KOREAN),
    "floating-pictures": p(LATIN) + p(floating(120, 60, ("margin", "<wp:align>right</wp:align>"), ("page", offset(20)), "wrapNone") + r(KOREAN)) + p(floating(200, 80, ("column", offset(50)), ("paragraph", offset(0)), "wrapTopAndBottom") + r(LATIN)) + p(floating(100, 50, ("column", offset(0)), ("paragraph", offset(40)), "wrapTopAndBottom") + r(KOREAN)) + p(floating(150, 60, ("page", offset(200)), ("paragraph", offset(0)), "wrapNone", 1) + r(LATIN)) + p(MIXED),
    "pictures-beside-text": p(floating(150, 90, ("column", offset(0)), ("paragraph", offset(0)), 'wrapSquare wrapText="bothSides"') + r(LATIN * 4)) + p(KOREAN * 2) + p(floating(150, 90, ("margin", "<wp:align>right</wp:align>"), ("paragraph", offset(10)), 'wrapSquare wrapText="bothSides"') + r(KOREAN * 4)) + p(LATIN * 3),
    "pictures-text-on-both-sides": p(floating(100, 90, ("column", offset(170)), ("paragraph", offset(0)), 'wrapSquare wrapText="bothSides"') + r(LATIN * 4)) + p(floating(100, 90, ("column", offset(120)), ("paragraph", offset(0)), 'wrapSquare wrapText="largest"') + r(KOREAN * 4)) + p(MIXED),
    "pictures-contour": p(tight(floating(160, 120, ("column", offset(0)), ("paragraph", offset(0)), 'wrapTight wrapText="bothSides"'), [(0, 0), (21600, 21600), (0, 21600)]) + r(LATIN * 5)) + p(tight(floating(160, 120, ("column", offset(140)), ("paragraph", offset(0)), 'wrapTight wrapText="bothSides"'), [(10800, 0), (21600, 10800), (10800, 21600), (0, 10800)]) + r(KOREAN * 5)) + p(MIXED),
    "pictures-below-earlier-text": p(LATIN * 4) + p(KOREAN * 2) + p(floating(150, 90, ("margin", offset(0)), ("margin", offset(30)), 'wrapSquare wrapText="bothSides"') + r(MIXED)) + p(LATIN),
    "pictures-text-on-one-side": p(floating(100, 90, ("column", offset(200)), ("paragraph", offset(0)), 'wrapSquare wrapText="right"') + r(LATIN * 4)) + p(floating(100, 90, ("column", offset(150)), ("paragraph", offset(0)), 'wrapSquare wrapText="left"') + r(KOREAN * 4)) + p(MIXED),
    "tabs": "".join(p(r(a) + TAB + r(b) + TAB + r(c), '<w:tabs><w:tab w:val="center" w:pos="4000"/><w:tab w:val="decimal" w:pos="7000"/></w:tabs>') for a, b, c in [("Item", "부서", "1.25"), ("Longer item", "개발부 둘째 팀", "1200.5")]) + "".join(p(r(title) + TAB + r(page), '<w:tabs><w:tab w:val="right" w:leader="dot" w:pos="9000"/></w:tabs>') for title, page in [("Introduction", "1"), ("추진 현황", "12"), ("Appendix", "108")]) + p(r("a") + TAB + r("default stops") + TAB + r("b")),
    "letter": (paragraphs(LATIN, 20), LETTER),
    "landscape": (paragraphs(KOREAN, 20), WIDE),
    "narrow-page": (paragraphs(MIXED, 20), NARROW),
    "sections": p(LATIN * 2) + p("", section(A4)) + p(KOREAN * 2) + p("", section(WIDE)) + p(MIXED * 2),
    "continuous-section": p(LATIN * 2) + p("", section(A4)) + p(KOREAN * 2, section(A4, '<w:type w:val="continuous"/>')) + p(MIXED * 2),
    "list-numbers": "".join(item(LATIN, 1) + item("Second level", 1, 1) + item(LATIN, 1, 1) + item("Third level", 1, 2) for _ in range(3)) + p("Between") + item("Starts anew", 4) + item("Goes on", 4),
    "list-bullets": "".join(item(LATIN, 2) + item("Second level", 2, 1) for _ in range(4)),
    "list-korean": "".join(item(KOREAN, 3) + item("둘째 수준", 3, 1) + item(MIXED, 3, 1) for _ in range(4)),
    "table": p("Before") + simple_table((3000, 3000, 3000), [("Name", "부서", "Amount"), ("Kim", "영업부", "1,200"), ("Lee", "개발부", "3,400")]) + p("After"),
    "table-wrapped": simple_table((2000, 4500, 2500), [(LATIN, KOREAN, MIXED)] * 4) + p("After"),
    "table-long": table((1500, 7500), [row([cell("No.", 1500), cell("내용", 7500)], HEADER)] + [row([cell(str(i), 1500), cell(MIXED, 7500)]) for i in range(1, 60)]) + p("After"),
    "table-whole-rows": table((4500, 4500), [row([cell(LATIN * 3, 4500), cell(KOREAN * 2, 4500)], WHOLE)] * 8) + p("After"),
    "table-merged": table(
        (3000, 3000, 3000),
        [
            row([cell("두 칸 병합", 6000, '<w:gridSpan w:val="2"/>'), cell("c", 3000)]),
            row([cell("down", 3000, '<w:vMerge w:val="restart"/>'), cell("b", 3000), cell("c", 3000)]),
            row([cell("", 3000, "<w:vMerge/>"), cell("b", 3000), cell("c", 3000)]),
        ],
    )
    + p("After"),
    "table-styled": '<w:tbl><w:tblPr><w:tblStyle w:val="Lines"/><w:tblW w:w="9000" w:type="dxa"/><w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid><w:gridCol w:w="3000"/><w:gridCol w:w="6000"/></w:tblGrid>'
    + row([cell("Item", 3000, '<w:shd w:val="clear" w:color="auto" w:fill="D9E2F3"/><w:vAlign w:val="center"/>'), cell("내용", 6000, '<w:shd w:val="clear" w:color="auto" w:fill="D9E2F3"/><w:vAlign w:val="bottom"/>')], '<w:trHeight w:val="800"/>')
    + "".join(row([cell(str(i), 3000, '<w:vAlign w:val="center"/>'), cell(MIXED, 6000)]) for i in range(1, 5))
    + "</w:tbl>"
    + p("After"),
    "table-design": '<w:tbl><w:tblPr><w:tblStyle w:val="Design"/><w:tblW w:w="9000" w:type="dxa"/><w:tblLayout w:type="fixed"/><w:tblLook w:val="04E0" w:firstRow="1" w:lastRow="1" w:firstColumn="1" w:lastColumn="0" w:noHBand="0" w:noVBand="1"/></w:tblPr><w:tblGrid><w:gridCol w:w="2000"/><w:gridCol w:w="5000"/><w:gridCol w:w="2000"/></w:tblGrid>'
    + "".join(row([cell(a, 2000), cell(b, 5000), cell(c, 2000)]) for a, b, c in [("부서", "내용", "Amount")] + [(f"Team {i}", MIXED, f"{i},200") for i in range(1, 6)] + [("합계", "Total", "18,000")])
    + "</w:tbl>"
    + p("After"),
    "table-aligned": table((4500, 4500), [row([cell(p("center", jc("center")), 4500), cell(p("오른쪽", jc("right")), 4500)])] * 5) + p("After"),
    "official-letter": p(r("협조 요청", "<w:b/>" + size(20)), jc("center")) + p("수신: 각 부서장") + p("제목: 2026년 예산 자료 제출 협조 요청") + paragraphs(KOREAN, 3, jc("both")) + simple_table((2000, 7000), [("제출 기한", "2026. 12. 31."), ("제출 방법", "전자 문서")]) + p("끝.", jc("right")),
    "report": "".join(p(f"{i}. 추진 현황", '<w:pStyle w:val="Heading1"/>') + paragraphs(KOREAN + MIXED, 4, jc("both")) + simple_table((3000, 6000), [("항목", "내용"), ("일정", MIXED)]) + p("") for i in range(1, 6)),
}

TYPES = f"""<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="png" ContentType="image/png"/>
<Override PartName="/word/document.xml" ContentType="{WORD}.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="{WORD}.styles+xml"/>
<Override PartName="/word/header.xml" ContentType="{WORD}.header+xml"/>
<Override PartName="/word/footer.xml" ContentType="{WORD}.footer+xml"/>
<Override PartName="/word/settings.xml" ContentType="{WORD}.settings+xml"/>
<Override PartName="/word/numbering.xml" ContentType="{WORD}.numbering+xml"/></Types>"""


def relations(**targets):
    relations = "".join(f'<Relationship Id="{kind}" Type="{OFFICE}/{kind}" Target="{target}"/>' for kind, target in targets.items())
    return f'<Relationships xmlns="{R}">{relations}</Relationships>'


folder.mkdir(parents=True, exist_ok=True)
for name, content in FILES.items():
    body, page = content if isinstance(content, tuple) else (content, A4)
    # LibreOffice takes a space after Korean text from the Korean font, but by the DOCX standard it
    # belongs to the Latin one. With one font for both, that does not hide other differences.
    has_korean = any("\uac00" <= c <= "\ud7a3" for c in body)
    styles = STYLES.replace('"Arial"', f'"{korean_font}"') if has_korean else STYLES
    with zipfile.ZipFile(folder / f"{name}.docx", "w", zipfile.ZIP_DEFLATED) as file:
        file.writestr("[Content_Types].xml", TYPES)
        file.writestr("_rels/.rels", relations(officeDocument="word/document.xml"))
        file.writestr("word/_rels/document.xml.rels", relations(styles="styles.xml", settings="settings.xml", numbering="numbering.xml", image="image.png", header="header.xml", footer="footer.xml"))
        file.writestr("word/styles.xml", styles)
        # Without it LibreOffice has default tabs of 709 twips instead of the 720 of the DOCX standard.
        file.writestr("word/settings.xml", f'<w:settings xmlns:w="{W}"><w:defaultTabStop w:val="720"/></w:settings>')
        file.writestr("word/numbering.xml", NUMBERING)
        file.writestr("word/header.xml", f'<w:hdr xmlns:w="{W}">{PAGE_HEADER}</w:hdr>')
        file.writestr("word/footer.xml", f'<w:ftr xmlns:w="{W}">{PAGE_FOOTER}</w:ftr>')
        file.writestr("word/image.png", png(80, 40))
        file.writestr("word/document.xml", f'<w:document xmlns:w="{W}"><w:body>{body}{section(page)}</w:body></w:document>')
print(len(FILES), "files")

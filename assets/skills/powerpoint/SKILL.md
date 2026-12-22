---
name: powerpoint
description: To make or change a PowerPoint file (.pptx, slides, a deck, スライド, パワポ), read this one and no other for .pptx: it needs nothing installed. Not needed only to read one, which read_file does.
---

# PowerPoint files

Make them with python-pptx, which this app's Python has: write a script with `create_file`, run it with `execute_command`. No PowerPoint or LibreOffice is needed, and none may be there. You cannot see the slides, so check them as in step 4.

## 1. Settle what each slide says

- One message to a slide, and its title says that message ("Sales grew 12% on the new plan", not "Sales").
- At most 5 or 6 short lines of words. What is said aloud goes to the speaker's notes.
- Figures are a native chart or table, which the user can change, never a picture of one.
- Every figure is worked out by the script from the data, those in titles, sentences and notes too (`f"{last - first:+,}"`): never write one you worked out in your head.
- Use only facts the user gave or you read. Mark a figure that is missing as one to fill in.
- If the user gave a template or an older deck, open that file and use its layouts and its colours. The start below is for when there is none.

## 2. Start from this

The library's own template is 4:3, with no Japanese face set. This makes it 16:9 (13.333 x 7.5 inches), and its titles and bodies real placeholders, which outlines and screen readers use.

```python
from pptx import Presentation
from pptx.chart.data import CategoryChartData
from pptx.dml.color import RGBColor
from pptx.enum.chart import XL_CHART_TYPE, XL_LEGEND_POSITION
from pptx.enum.text import MSO_ANCHOR, PP_ALIGN
from pptx.util import Inches, Pt

FACE = "Yu Gothic"  # for a deck in English alone: "Segoe UI"
INK, SOFT, MAIN = RGBColor(0x22, 0x2B, 0x38), RGBColor(0x5B, 0x67, 0x78), RGBColor(0x1F, 0x5F, 0xA8)

prs = Presentation()
prs.slide_width, prs.slide_height = Inches(13.333), Inches(7.5)
master = prs.slide_master
theme = master.part.part_related_by("http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme")
theme._blob = theme.blob.replace(b'<a:latin typeface="Calibri"/>', f'<a:latin typeface="{FACE}"/>'.encode()).replace(b'<a:ea typeface=""/>', f'<a:ea typeface="{FACE}"/>'.encode())


def place(shape, left, top, width, height):
    shape.left, shape.top, shape.width, shape.height = Inches(left), Inches(top), Inches(width), Inches(height)


def style(frame, size, color=INK, bold=False, align=None, gap=6):
    """Every run of a text frame: set the words first."""
    frame.word_wrap = True
    for paragraph in frame.paragraphs:
        paragraph.space_after = Pt(gap)
        if align is not None:
            paragraph.alignment = align
        for run in paragraph.runs:
            run.font.size, run.font.bold, run.font.color.rgb = Pt(size), bold, color


def slide_with(title, layout=5):  # 0: title slide, 1: title and body, 5: title only, 6: blank
    slide = prs.slides.add_slide(prs.slide_layouts[layout])
    if slide.shapes.title is not None:
        slide.shapes.title.text = title
        place(slide.shapes.title, 0.7, 0.45, 11.9, 0.9)
        slide.shapes.title.text_frame.vertical_anchor = MSO_ANCHOR.MIDDLE
        style(slide.shapes.title.text_frame, 30, bold=True, align=PP_ALIGN.LEFT, gap=0)
    return slide


def words(slide, text, left, top, width, height, size=18, **how):
    box = slide.shapes.add_textbox(0, 0, 0, 0)
    place(box, left, top, width, height)
    box.text_frame.text = text
    style(box.text_frame, size, **how)
    return box
```

## 3. The kinds of slide

```python
# the title slide
slide = slide_with("新プランで売上が 12% 伸びた", 0)
place(slide.shapes.title, 0.9, 2.4, 11.5, 1.4)
style(slide.shapes.title.text_frame, 40, bold=True, align=PP_ALIGN.LEFT)
slide.placeholders[1].text = "2026 年度 上期の報告"
place(slide.placeholders[1], 0.9, 4.0, 11.5, 0.8)
style(slide.placeholders[1].text_frame, 20, color=SOFT, align=PP_ALIGN.LEFT)

# points (the layout makes them bullets: never type "・" or "- " yourself)
slide = slide_with("伸びたのは既存の顧客", 1)
body = slide.placeholders[1]
place(body, 0.7, 1.7, 11.9, 4.8)
body.text_frame.text = "継続率が 91% に上がった\n単価の高いプランへの移行が増えた\n解約の理由は価格から機能へ移った"
style(body.text_frame, 22, gap=12)
slide.notes_slide.notes_text_frame.text = "継続率は 6 月から数え方が変わっている。"

# a chart, with what it means beside it
slide = slide_with("第 2 四半期から差が開いた")
data = CategoryChartData()
data.categories = ["Q1", "Q2", "Q3"]
data.add_series("2025", (100, 104, 108))
data.add_series("2026", (101, 113, 121))
chart = slide.shapes.add_chart(XL_CHART_TYPE.COLUMN_CLUSTERED, Inches(0.7), Inches(1.7), Inches(7.6), Inches(4.9), data).chart
chart.has_legend, chart.legend.position, chart.legend.include_in_layout = True, XL_LEGEND_POSITION.BOTTOM, False
chart.font.size, chart.value_axis.major_gridlines.format.line.color.rgb = Pt(14), RGBColor(0xDD, 0xE1, 0xE7)
for series, color in zip(chart.plots[0].series, (RGBColor(0xB4, 0xBE, 0xCB), MAIN)):
    series.format.fill.solid()
    series.format.fill.fore_color.rgb = color
words(slide, "Q3 の差は 13 ポイント\n新プランは 4 月に始めた", 8.8, 1.9, 3.8, 2.5, size=20, gap=12)

# a table: 0.45 inches or more to a row of 16 points
slide = slide_with("プラン別の内訳")
rows = [("プラン", "顧客数", "前年比"), ("基本", "1,204", "+2%"), ("上位", "386", "+31%")]
table = slide.shapes.add_table(len(rows), 3, Inches(0.7), Inches(1.7), Inches(11.9), Inches(0.5 * len(rows))).table
for y, row in enumerate(rows):
    for x, value in enumerate(row):
        cell = table.cell(y, x)
        cell.text, cell.vertical_anchor = value, MSO_ANCHOR.MIDDLE
        style(cell.text_frame, 16, color=RGBColor(0xFF, 0xFF, 0xFF) if y == 0 else INK, bold=y == 0, align=PP_ALIGN.RIGHT if x else PP_ALIGN.LEFT, gap=0)
        if y == 0:
            cell.fill.solid()
            cell.fill.fore_color.rgb = MAIN

prs.save("report.pptx")
```

- Words are 16 points or more, titles 28 to 40, margins 0.6 inches or more, one accent colour. A full-width letter is as wide as its size: at 20 points, 3.6 of them to an inch.
- A picture: `slide.shapes.add_picture(path, left, top, width=...)`, with width or height alone, so that it keeps its shape. Say what it shows: `picture._element.nvPicPr.cNvPr.set("descr", "...")`.
- `auto_size` and "shrink text on overflow" do nothing until someone edits the words in PowerPoint: make the words fit.
- An empty placeholder shows "Click to add text" to whoever edits the file: fill it, or take it away with `shape._element.getparent().remove(shape._element)`.

To change a file that is there, open it with `Presentation(path)` and set the text of its runs, not of the whole frame, which would lose their style. Save it under a new name unless the user asked for that file itself to be changed.

## 4. Check it

Read the saved file with `read_file`. It gives the words of each slide, its tables, the charts' figures and the notes, and a line `(layout: ...)` for what looks wrong: words that run out of their box, boxes over each other, what goes off the slide, empty placeholders. Change the script, run it and read the file again until none is left that you did not mean. They are estimates: do not shrink words under 16 points to be rid of one, but take words out or split the slide.

Then tell the user where the file is and what is on it, and that you checked the layout by estimate and have not seen it as PowerPoint shows it.

"""Generate document preview fixtures locally without starting an office suite.
Requires Python 3, XlsxWriter, openpyxl, xlwt, xlrd, python-docx and python-pptx.
Run python tests/office-fixtures.py NEW-DIRECTORY and set STRATA_TEST_OFFICE to
the resulting directory when running the ignored tests in tests/office.rs.
"""
from pathlib import Path
import argparse
import xlsxwriter,openpyxl,xlrd,xlwt,docx,pptx
from pptx.util import Inches
def generate(root):
    root.mkdir()
    for feature in ["shared","inline"]:
        path=root/(feature+".xlsx")
        if feature=="shared":
            with xlsxwriter.Workbook(str(path)) as book:
                a=book.add_worksheet("收支 & 核对")
                a.write_string("B2","第一站  A & B")
                a.write_boolean("D2",True)
                a.write_number("AA25",123.25)
                b=book.add_worksheet("第二页")
                b.write_string("A1","资料")
                b.write_formula("B3","=64+6",None,70)
                b.write_rich_string("D9","中文",book.add_format({"bold":True}),"复核")
        else:
            book=openpyxl.Workbook()
            a=book.active
            a.title="收支 & 核对"
            a["B2"]="第一站  A & B"
            a["D2"]=True
            a["AA25"]=123.25
            b=book.create_sheet("第二页")
            b["A1"]="资料"
            b["B3"]="=64+6"
            b["D9"]="中文复核"
            book.save(path)
        ref=openpyxl.load_workbook(path,read_only=True,data_only=True)
        assert ref.sheetnames==["收支 & 核对","第二页"]
        assert ref.active["B2"].value=="第一站  A & B" and ref.active["D2"].value==True
        assert ref.active["AA25"].value==123.25
        assert ref["第二页"]["D9"].value=="中文复核"
        assert ref["第二页"]["B3"].value==(70 if feature=="shared" else None)
        ref.close()
    old=xlwt.Workbook()
    a=old.add_sheet("档案")
    for j in range(700):
        a.write(j,0,f"第{j+1:04d}项中文测量")
        a.write(j,2,j-60)
        a.write(j,3,j+0.125)
    a.write(0,9,True)
    b=old.add_sheet("确认")
    b.write(15,3,"已核对")
    old.save(str(root/"biff8.xls"))
    check=xlrd.open_workbook(root/"biff8.xls")
    assert check.sheet_by_index(0).cell_value(699,0)=="第0700项中文测量"
    assert check.sheet_by_index(1).cell_value(15,3)=="已核对"
    w=docx.Document()
    w.add_heading("核对 01",0)
    entry=w.add_paragraph("中文段落 & 数据")
    entry.add_run("一二三").bold=True
    w.add_paragraph("后续文字")
    w.save(root/"notes.docx")
    p=pptx.Presentation()
    for name in ["银杏小径","第二幅 & 夕阳","结尾页"]:
        slide=p.slides.add_slide(p.slide_layouts[6])
        slide.shapes.add_textbox(Inches(1),Inches(1),Inches(6),Inches(1)).text=name
    order=p.slides._sldIdLst
    order.insert(0,order[2])
    p.save(root/"slides.pptx")
    print("Wrote 5 fresh previews; spreadsheets checked with independent readers.")
if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("directory",type=Path)
    opt=ap.parse_args()
    generate(opt.directory)

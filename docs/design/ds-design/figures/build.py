# -*- coding: utf-8 -*-
"""生成顶层模块架构图 top-level-modules.svg。"""
import os, html
HERE = os.path.dirname(os.path.abspath(__file__))
def esc(s): return html.escape(s, quote=True)

INK, INK2, INK3 = '#1A1A1E', '#5F5D57', '#8E8B83'
LINE = '#8A8780'

STYLE = '''<style>
text{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Hiragino Sans GB","Noto Sans SC","Microsoft YaHei",sans-serif;fill:#1A1A1E;}
.mono{font-family:ui-monospace,"SF Mono",Menlo,Consolas,"Liberation Mono",monospace;}
</style>'''

class S:
    def __init__(s,w,h): s.w,s.h=w,h; s.p=[]
    def a(s,x): s.p.append(x)
    def rect(s,x,y,w,h,fill='#fff',stroke='#C9C6BD',rx=8,sw=1.2,dash=None):
        d=f' stroke-dasharray="{dash}"' if dash else ''
        s.a(f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{rx}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"{d}/>')
    def line(s,x1,y1,x2,y2,stroke=LINE,sw=1.3,dash=None,me=None,ms=None,cap='butt'):
        d=f' stroke-dasharray="{dash}"' if dash else ''
        e=(f' marker-end="url(#{me})"' if me else '')+(f' marker-start="url(#{ms})"' if ms else '')
        s.a(f'<line x1="{x1:.1f}" y1="{y1:.1f}" x2="{x2:.1f}" y2="{y2:.1f}" stroke="{stroke}" stroke-width="{sw}" stroke-linecap="{cap}"{d}{e}/>')
    def path(s,d,stroke=LINE,sw=1.3,dash=None,me=None,fill='none'):
        a=f' stroke-dasharray="{dash}"' if dash else ''
        b=f' marker-end="url(#{me})"' if me else ''
        s.a(f'<path d="{d}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}" stroke-linecap="butt" stroke-linejoin="round"{a}{b}/>')
    def t(s,x,y,txt,size=12,weight=400,fill=INK,anchor='start',vc=None,cls=None,rot=None):
        a=f' text-anchor="{anchor}"' if anchor!='start' else ''
        b=f' dominant-baseline="{vc}"' if vc else ''
        c=f' class="{cls}"' if cls else ''
        d=f' transform="rotate({rot} {x:.1f} {y:.1f})"' if rot is not None else ''
        s.a(f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" font-weight="{weight}" fill="{fill}"{a}{b}{c}{d}>{esc(txt)}</text>')
    def out(s):
        return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{s.w}" height="{s.h}" viewBox="0 0 {s.w} {s.h}">'
                +STYLE+''.join(s.p)+'</svg>')

d=S(1520,960); d.a('<rect x="0" y="0" width="1520" height="960" fill="#FFFFFF"/>')
for mid,c in [('g',LINE),('b','#6F8FC4'),('a','#C08A2E')]:
    d.a(f'<marker id="{mid}" viewBox="0 0 8 8" refX="7.2" refY="4" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,0 L8,4 L0,8 Z" fill="{c}"/></marker>')

def mod(x,y,w,h,title,sub,rx=10,fill='#FFFFFF',stroke='#C9C6BD',sw=1.2,dash=None):
    d.rect(x,y,w,h,fill,stroke,rx,sw,dash)
    d.t(x+16,y+28,title,13.5,700,INK)
    if sub:
        for i,ln in enumerate(sub): d.t(x+16,y+48+i*17,ln,10.5,400,INK2)

def container(x,y,w,h,title,tag=None,tagcolor='#C08A2E',fill='#FFFFFF',stroke='#C9C6BD'):
    d.rect(x,y,w,h,fill,stroke,12,1.4)
    d.t(x+16,y+27,title,13.5,700,INK)
    if tag:
        tw=14+9*len(tag)
        d.rect(x+w-16-tw,y+13,tw,18,'#FFF8E9',tagcolor,4,1)
        d.t(x+w-16-tw/2,y+22,tag,9,700,tagcolor,'middle','central')

def sub(x,y,w,h,name,en,l1,l2):
    d.rect(x,y,w,h,'#FFFFFF','#DDD9D0',7,1)
    d.t(x+11,y+24,name,12,700,INK)
    d.t(x+11,y+38,en,8.8,400,INK3)
    d.t(x+11,y+62,l1,9.8,400,INK2)
    d.t(x+11,y+76,l2,9.8,400,INK2)

# ---------- 模块 ----------
mod(80,90,300,100,'M1 · 世界 World',['时钟推进 · 事件源','他人行动 · 环境过程'])
mod(80,230,300,100,'M2 · 在场 Presence',['区块状态机 · 可用性','中断掩码 · 打断代价'])
mod(440,90,340,100,'M7 · 基质 Substrate',['LLM 提供方 ×N · 嵌入','关系/记忆存储'],dash='5 4',fill='#FBFAF7',stroke='#B8B4AA')

container(440,230,340,340,'M3 · 脑区 Brain',tag='unsafe',tagcolor='#C08A2E',fill='#FFFDF7',stroke='#D9A441')
for i,(n,e,a,b) in enumerate([('注意','Attention','显著度 · 注意力准入','什么进入了「我」的注意'),
                              ('评价','Appraisal','情绪冲量 · 关系微调','有界 · 有据 · 不可改命定'),
                              ('社会推理','Theory','二阶心智模型','他此刻怎么想 · 他知道什么'),
                              ('表达','Expression','唯一措辞生成','grounding 由内核给')]):
    x=456+(i%2)*162; y=280+(i//2)*144
    sub(x,y,148,130,n,e,a,b)

container(880,230,340,340,'M4 · 生命过程 Life',fill='#FCFDFC',stroke='#8FB3AB')
for i,(n,e,a,b) in enumerate([('驱动 · 意图','Intent','驱动 · 未闭环 · 厌倦','我现在要什么'),
                              ('投影','Projection','grounding 编译','上下文预算 · 缺席即缺席'),
                              ('行为','Behavior','说 / 做 / 等 / 不说','效果分派 · 延迟'),
                              ('慢认知','Slow','巩固 · 自叙','后台 · 每区块 / 每周')]):
    x=896+(i%2)*162; y=280+(i//2)*144
    sub(x,y,148,130,n,e,a,b)

d.rect(440,630,780,70,'#F4F7FC','#6F8FC4',10,1.4)
d.t(456,662,'M5 · 提交 Commit',13.5,700,INK)
d.t(456,684,'结构校验 · 域校验(谁的记忆) · 不变量校验 —— 只能拒绝,不能写入',10.5,400,INK2)

d.rect(80,760,1360,140,'#F7F9FD','#6F8FC4',12,1.4)
d.t(96,788,'M6 · 正典 Canon · 唯一真源',13.5,700,INK)
d.t(352,788,'所有模块只读 · 只有提交可写',10.5,400,INK3)
for i,(n,sb) in enumerate([('自我','命定 / 慢变 / 快变'),('世界','共享 · 可查询 · 有时间'),('关系','每人一格 · 关系向量'),
                           ('事件日志','append-only 真源'),('派生记忆','有损 · 可漂移')]):
    x=96+i*266
    d.rect(x,806,250,74,'#FFFFFF','#C3D2EA',7,1)
    d.t(x+12,830,n,11.5,700,'#22457A')
    d.t(x+12,852,sb,9.8,400,INK2)

# ---------- 接口 ----------
d.line(230,190,230,228,me='g')
d.t(238,214,'tick',9,400,INK3,cls='mono')

d.line(380,280,436,280,me='g')
d.t(408,272,'admit',9,400,INK3,'middle',cls='mono')

d.line(780,310,876,310,me='g')
d.t(828,302,'appraise',9,400,INK3,'middle',cls='mono')
d.line(876,430,784,430,me='g')
d.t(828,422,'render',9,400,INK3,'middle',cls='mono')

d.line(610,190,610,228,'#C08A2E',1.3,'4 4',me='a',ms='a')
d.t(620,214,'unsafe::oracle',9,400,'#A8761F',cls='mono')

d.line(600,570,600,628,me='g')
d.t(592,600,'propose',9,400,INK3,'middle',cls='mono',rot=-90)
d.line(1050,570,1050,628,me='g')
d.t(1042,600,'propose',9,400,INK3,'middle',cls='mono',rot=-90)

d.line(830,700,830,758,me='b')
d.t(840,732,'commit',9,400,'#4A6FA8',cls='mono')

# read bus
d.line(80,830,40,830,'#6F8FC4',1.2)
d.line(40,830,40,140,'#6F8FC4',1.2)
for yy in (140,280,400):
    d.line(40,yy,76 if yy!=400 else 436,yy,'#6F8FC4',1.2,'5 4',me='b')
d.t(32,520,'read::snapshot',9,400,'#4A6FA8','middle',cls='mono',rot=-90)
d.line(1440,830,1470,830,'#6F8FC4',1.2)
d.line(1470,830,1470,400,'#6F8FC4',1.2)
d.line(1470,400,1224,400,'#6F8FC4',1.2,'5 4',me='b')

# feedback
d.path('M 1050 230 L 1050 60 L 230 60 L 230 86','#2C8577',1.5,'5 5',me='g')
d.t(640,50,'effect  ·  说 / 做 / 等 / 不说',9.5,500,'#2C8577','middle')

# ---------- 图例 ----------
d.line(80,930,112,930,LINE,1.3,me='g'); d.t(120,934,'调用 / 提案',10,400,INK2)
d.line(230,930,262,930,'#6F8FC4',1.2,'5 4',me='b'); d.t(270,934,'只读',10,400,INK2)
d.line(330,930,362,930,'#C08A2E',1.3,'4 4',me='a',ms='a'); d.t(370,934,'unsafe(唯一触碰 LLM)',10,400,INK2)
d.line(540,930,572,930,'#2C8577',1.5,'5 5',me='g'); d.t(580,934,'效果(改变世界)',10,400,INK2)
d.line(720,930,752,930,'#B8B4AA',1.2,'5 4'); d.t(760,934,'外部 / 可替换',10,400,INK2)

open(os.path.join(HERE,'top-level-modules.svg'),'w',encoding='utf-8').write(d.out())
print('ok')

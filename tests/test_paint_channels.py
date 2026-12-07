import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

AGENT_TEMPLATE = Path(__file__).resolve().parents[1] / "native/rust/guard-profile/src/param_draw_hook.js"

class PaintTests(unittest.TestCase):
    def test_real_js_paint_restoration_channels_and_drain(self):
        src = AGENT_TEMPLATE.read_text(encoding="utf-8")
        layout={'text_offset':0x100,'len_offset':16,'cap_offset':24,
                'inline_capacity':7,'draw_export':'static','source_draw_export':'source',
                'source_draw_bytes':'dd','source_class':'.?AVCECStaticTextElement@internal@ecp@@'}
        popup=dict(layout,text_offset=0x180,draw_exports=['popup','popupbutton'])
        values={'__MAP__':{'Amount':'数量','Screen':'滤色','S_Glow':'S_辉光','Threshold':'阈值'},
                '__TEXT__':layout,'__POPUP__':popup,
                '__TEXT_EXCLUDED__':['S_Glow','Threshold'], '__PRE_RVA__':16,
                '__CALL_RVA__':32,'__RET_RVA__':48,'__PRE_BYTES__':'aa',
                '__CALL_BYTES__':'bb','__RET_HEX__':'cc','__SLOT__':40}
        for k,v in values.items():src=src.replace(k,json.dumps(v,ensure_ascii=False))
        node=shutil.which('node')
        if not node:self.skipTest('node unavailable')
        harness=Path(__file__).resolve().parent/'js'/'paint_channels.mjs'
        with tempfile.TemporaryDirectory(prefix='aeloc_paint_js_') as td:
            candidate=Path(td)/'candidate.js'
            candidate.write_text(src,encoding='utf-8')
            p=subprocess.run([node,str(harness),str(candidate)],
                             capture_output=True,text=True,encoding='utf-8',timeout=15)
        self.assertEqual(p.returncode,0,p.stderr+p.stdout)

if __name__=='__main__':
    unittest.main(verbosity=2)

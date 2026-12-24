from pathlib import Path
from difflib import unified_diff
from zipfile import ZipFile, ZIP_DEFLATED
root=Path('../filter-review')
dst=root/'final'
with (dst/'changes.patch').open('w') as f:
    for old in sorted((root/'before').iterdir()):
        ps=[p for p in Path('crates').rglob(old.name) if p.as_posix() in [
            'crates/mm-core/src/'+x for x in ['facts.rs','control/model.rs','control/model/service.rs','joint/service_base.rs','control/passage.rs','control/fair.rs','control/risk.rs','control/quote.rs']]+[
            'crates/exchange-connectors/src/'+x for x in ['model_lifecycle/public_learner.rs','model_lifecycle/public_learner/official_mark.rs','research.rs']]]
        p=Path('docs')/old.name if old.suffix=='.md' else ps[0]
        f.writelines(unified_diff(old.read_text().splitlines(True),p.read_text().splitlines(True),'a/'+str(p),'b/'+str(p)))
    for n in ['event_condition','latent_study','stage_audit','public_opportunity','test_latent_study']:
        p=Path('verification')/(n+'.py')
        assert p.read_bytes()==(dst/p).read_bytes()
        f.write('diff --git a/'+str(p)+' b/'+str(p)+'\nnew file mode 100644\n')
        f.writelines(unified_diff([],p.read_text().splitlines(True),'/dev/null','b/'+str(p)))
with ZipFile(root.with_suffix('.zip'),'w',compression=ZIP_DEFLATED) as z:
    for p in sorted(dst.rglob('*')):
        if p.is_file() and p.name not in {'study','study.gz','dedup','.DS_Store'} and ('new' not in p.parts or p.name in ('SHA256SUMS','capture.tar.gz')):
            z.write(p,p.relative_to(dst))
    for f in ('check.log','zig.log','final-build.log','instrument/stage.json'):
        z.write(root/f,f)

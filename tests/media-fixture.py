"""Create only a synthetic, silent diagnostic pattern. No user drives involved."""
import os,subprocess,tempfile,pathlib
with tempfile.TemporaryDirectory() as d:
    subprocess.run(["ffmpeg","-n","-nostdin","-v","error","-f","lavfi","-i","color=c=red:s=160x96:d=1:r=10","-f","lavfi","-i","color=c=blue:s=160x96:d=1:r=10","-filter_complex","[0:v][1:v]concat=n=2:v=1:a=0,drawbox=x=0:y=0:w=iw:h=20:color=white:t=fill","-threads","1","-c:v","libx264","-g","5","-an","-pix_fmt","yuv420p","-movflags","faststart","frames.mp4"],cwd=d,check=True)
    subprocess.run(["cargo","test","--release","--locked","--test","previews","--","--include-ignored","--test-threads=1"],env=dict(os.environ,STRATA_TEST_MEDIA=d),cwd=pathlib.Path(__file__).resolve().parents[1],check=True)

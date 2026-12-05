/* Voxy renderer core - extracted verbatim from docs/voxy-companion-spec.html (Voxy class + drawEdgeTab).
   Keep in sync with the spec when the companion anatomy changes. */
const TAU = Math.PI * 2;
const ROLES = {
  lead:{name:'Lead',hue:'#16B9E6',job:'Orchestrator · splits the goal, reviews every verify',prop:'crown'},
  model:{name:'Model',hue:'#3B82F6',job:'Blockout, topology, UVs',prop:'cube'},
  rig:{name:'Rig',hue:'#8B5CF6',job:'Joints, controls, IK/FK',prop:'bone'},
  skin:{name:'Skin',hue:'#10B981',job:'Weights, binds, deformers',prop:'brush'},
  anim:{name:'Anim',hue:'#F43F5E',job:'Keys, curves, cycles',prop:'key'},
  param:{name:'Param',hue:'#F59E0B',job:'Attributes, sliders, presets',prop:'slider'},
  lookdev:{name:'Lookdev',hue:'#F97316',job:'Shaders, lights, renders',prop:'sphere'},
  code:{name:'Code',hue:'#EC4899',job:'Scripts, docs, tools',prop:'code'},
};
function rgb(h){h=h.replace('#','');return[parseInt(h.slice(0,2),16),parseInt(h.slice(2,4),16),parseInt(h.slice(4,6),16)]}
function mix(a,b,t){const A=rgb(a),B=rgb(b);return 'rgb('+A.map((v,i)=>Math.round(v+(B[i]-v)*t)).join(',')+')'}
function angDiff(a,b){let d=a-b;while(d>Math.PI)d-=TAU;while(d<-Math.PI)d+=TAU;return d}
function clamp(v,a,b){return Math.max(a,Math.min(b,v))}
function spring(s,target,k,c,dt){const a=k*(target-s.x)-c*s.v;s.v+=a*dt;s.x+=s.v*dt}

/* Original Voxy (voxy.spec.v1): living-SubD rounded cube, 2.5D side bevel,
   voxel-square eyes with dark pupils + catchlight, floating voxel hands,
   gold 3-point crown for the Lead. Spring outline keeps the touch squish. */
const EYE='#E9F6FB',PUPIL='#0B1F45',BLUSH='#5EEAD4',COBALT='#1E3A8A';
function lighten(h,a){const c=rgb(h);return 'rgb('+c.map(x=>Math.min(255,Math.round(x+a))).join(',')+')'}
function sideOf(h){const c=rgb(h),k=rgb(COBALT);const s=[c[0]*.62,c[1]*.68,c[2]*.86];return 'rgb('+s.map((v,i)=>Math.round(v+(k[i]-v)*.35)).join(',')+')'}
function drawVoxelHand(ctx,x,y,r,hue,press=0){const hr=Math.max(3.6,r*.25),w=hr*2.1,h=hr*1.85*(1-press*.2);
  ctx.fillStyle='rgba(8,12,22,.43)';ctx.beginPath();ctx.roundRect(x-w/2+1,y-h/2+1.5,w,h,hr*.62);ctx.fill();
  ctx.fillStyle=lighten(hue,28);ctx.beginPath();ctx.roundRect(x-w/2,y-h/2,w,h,hr*.62);ctx.fill();
  ctx.strokeStyle='rgba(233,246,251,.78)';ctx.lineWidth=Math.max(1,r*.035);ctx.stroke()}
class Voxy{
  constructor(o={}){
    this.hue=o.hue||ROLES.lead.hue; this.side=sideOf(this.hue); this.crown=!!o.crown; this.r=o.r||40; this.x=o.x||0; this.y=o.y||0;
    this.N=72; this.off=new Float32Array(this.N); this.vel=new Float32Array(this.N); this.tgt=new Float32Array(this.N);
    this.sx={x:1,v:0}; this.sy={x:1,v:0}; this.lean={x:0,v:0}; this.subd={x:.5,v:0}; this.hop={x:0,v:0};
    this.tsx=1; this.tsy=1; this.tlean=0; this.tears=1; this.tsubd=.5; this.bevel=o.bevel??.22;
    this.expr='open'; this.look={x:0,y:0}; this.lk={x:0,y:0}; this.blush=0; this.bl=0; this.mouth=null; this.badge=null;
    this.hands=o.hands||'float'; this.hp=[{x:-1.08,y:.34},{x:1.08,y:.34}]; this.pointAt=null; this.reach=1.24; this.press=0;
    this.prop=o.prop||null; this.showProp=false;
    this.t=Math.random()*10; this.blinkT=1+Math.random()*4; this.blink=0; this.purr=0; this.glow=0; this.fx=[]; this.alpha=1;
    this.shadow=!!o.shadow; this.shakeX=0;
  }
  get ry(){return this.r*.96}
  Rab(th,a,b){const s=clamp(this.subd.x,.12,.9);const n=2+(1-s)/s*1.2;const c=Math.abs(Math.cos(th)),si=Math.abs(Math.sin(th));return 1/Math.pow(Math.pow(c/a,n)+Math.pow(si/b,n),1/n)}
  R(th){return this.Rab(th,this.r*1.02,this.r*.96)}
  clearDent(){this.tgt.fill(0)}
  dent(angle,depth,w=.5){for(let i=0;i<this.N;i++){const th=i/this.N*TAU;const d=angDiff(th,angle);this.tgt[i]=Math.min(this.tgt[i],-depth*Math.exp(-((d/w)**2)))}}
  impulse(sx,sy){this.sx.v+=sx;this.sy.v+=sy}
  emit(type,n=1){for(let i=0;i<n;i++)this.fx.push({type,x:(Math.random()-.5)*this.r*1.4,y:-this.ry*2-Math.random()*this.r*.3,vx:(Math.random()-.5)*this.r*.8,vy:-this.r*(.6+Math.random()*.6),life:1.4,age:0})}
  center(){return[this.x+this.shakeX,this.y-this.ry*this.sy.x+this.hop.x]}
  eyes(){const r=this.r;const fb=r*(this.bevel*.48+this.lk.x*.22);const[cx,cy]=this.center();return[cx+fb+this.lk.x*r*.16,cy+this.lk.y*r*.19]}
  handTargets(){const t=this.t,f=k=>.34+Math.sin(t*3.4+k*1.4)*.08;
    const toward=(reach)=>{let dx=0,dy=1;if(this.pointAt){const L=Math.hypot(this.pointAt.x,this.pointAt.y)||1;dx=this.pointAt.x/L;dy=this.pointAt.y/L}const side=dx>=0?1:-1;return{p:{x:dx*reach+side*.18*(-dy),y:dy*reach+.14},side}};
    switch(this.hands){
      case 'grip':return[{x:-.72,y:.98},{x:.72,y:.98}];
      case 'type':return[{x:-.46,y:.98-Math.max(0,Math.sin(t*15))*.24},{x:.46,y:.98-Math.max(0,Math.sin(t*15+Math.PI))*.24}];
      case 'point':case 'press':{const reach=this.hands==='press'?this.reach:1.24+Math.sin(t*8)*.14;const{p,side}=toward(reach);return side>0?[{x:-1.08,y:f(-1)},p]:[p,{x:1.08,y:f(1)}]}
      case 'cheer':return[{x:-1.12,y:-.58-Math.abs(Math.sin(t*10.5-.6))*.22},{x:1.12,y:-.58-Math.abs(Math.sin(t*10.5+.6))*.22}];
      case 'dangle':return[{x:-.66+Math.sin(t*3)*.05,y:1.28},{x:.66+Math.sin(t*3+1)*.05,y:1.28}];
      case 'cover':return[{x:-.29,y:.02},{x:.29,y:.02}];
      case 'hold':return[{x:-.44,y:.66},{x:.44,y:.66}];
      case 'knead':return[{x:-.5,y:.98-Math.max(0,Math.sin(t*7))*.14},{x:.5,y:.98-Math.max(0,Math.sin(t*7+Math.PI))*.14}];
      case 'up':return[{x:-1.1,y:.05},{x:1.1,y:.05}];
      case 'think':return[{x:-1.08,y:f(-1)},{x:.38,y:.62}];
      default:return[{x:-1.08,y:f(-1)},{x:1.08,y:f(1)}];
    }}
  update(dt){dt=Math.min(dt,1/30);this.t+=dt;
    for(let i=0;i<this.N;i++){const a=180*(this.tgt[i]-this.off[i])-14*this.vel[i];this.vel[i]+=a*dt;this.off[i]+=this.vel[i]*dt}
    spring(this.sx,this.tsx,220,16,dt);spring(this.sy,this.tsy,220,16,dt);spring(this.lean,this.tlean,120,14,dt);spring(this.subd,this.tsubd,90,13,dt);spring(this.hop,0,260,10,dt);
    const f=Math.min(1,dt*10);this.lk.x+=(this.look.x-this.lk.x)*f;this.lk.y+=(this.look.y-this.lk.y)*f;
    this.bl+=(this.blush-this.bl)*Math.min(1,dt*6);
    this.blinkT-=dt;if(this.blinkT<0){this.blink=.14;this.blinkT=4.2+Math.random()*1.5}if(this.blink>0)this.blink-=dt;
    const ht=this.handTargets(),hf=Math.min(1,dt*14);for(let k=0;k<2;k++){this.hp[k].x+=(ht[k].x-this.hp[k].x)*hf;this.hp[k].y+=(ht[k].y-this.hp[k].y)*hf}
    for(const p of this.fx){p.age+=dt;p.x+=p.vx*dt;p.y+=p.vy*dt;p.vy*=.98}
    this.fx=this.fx.filter(p=>p.age<p.life)}
  tf(px,py){const ry=this.ry,sx=this.sx.x,sy=this.sy.x;return[px*sx+this.lean.x*(ry-py)*.35*sx+this.shakeX,(py-ry)*sy+this.hop.x]}
  path(ctx,pts){const N=pts.length,mid=(a,b)=>[(a[0]+b[0])/2,(a[1]+b[1])/2];let m=mid(pts[N-1],pts[0]);ctx.beginPath();ctx.moveTo(m[0],m[1]);
    for(let i=0;i<N;i++){const p=pts[i],q=pts[(i+1)%N],mm=mid(p,q);ctx.quadraticCurveTo(p[0],p[1],mm[0],mm[1])}ctx.closePath()}
  draw(ctx){
    const r=this.r,ry=this.ry;ctx.save();ctx.translate(this.x,this.y);ctx.globalAlpha=this.alpha;
    if(this.shadow){ctx.fillStyle='rgba(0,0,0,.10)';ctx.beginPath();const lift=Math.max(0,-this.hop.x)/r;ctx.ellipse(0,2,r*.95*(1-lift*.3)*this.sx.x,r*.12,0,0,TAU);ctx.fill()}
    if(this.glow>0.01){const[cx,cy]=this.tf(0,-r*1.05);const g=ctx.createRadialGradient(cx,cy,0,cx,cy,r*1.2);g.addColorStop(0,'rgba(250,204,21,'+(.45*this.glow)+')');g.addColorStop(1,'rgba(250,204,21,0)');ctx.fillStyle=g;ctx.beginPath();ctx.arc(cx,cy,r*1.2,0,TAU);ctx.fill()}
    const a=r*1.02,b=r*.96,fs=r*clamp(this.bevel*.72+this.lk.x*.22,-.28,.34),a2=Math.max(r*.55,a-Math.abs(fs)*.62),fy=this.lk.y*r*.06;
    const br=r*.012*Math.sin(this.t*2.2);
    const outline=(aa,ox,oy)=>{const pts=[];for(let i=0;i<this.N;i++){const th=i/this.N*TAU;const R=this.Rab(th,aa,b)+this.off[i]+br+(this.purr?r*.014*Math.sin(this.t*70+i*1.7)*this.purr:0);pts.push(this.tf(ox+Math.cos(th)*R,oy+Math.sin(th)*R))}return pts};
    const drawHands=(front)=>{for(let k=0;k<2;k++){const h=this.hp[k];const isFront=h.y>-.2||this.hands==='cover';if(isFront!==front)continue;const[hx,hy]=this.tf(h.x*r,h.y*r);
      const active=(this.hands==='press'||this.hands==='point')&&((this.pointAt&&this.pointAt.x>=0)?k===1:k===0);drawVoxelHand(ctx,hx,hy,r,this.hue,active?this.press:0)}};
    drawHands(false);
    ctx.fillStyle=this.side;this.path(ctx,outline(a,0,0));ctx.fill();
    ctx.fillStyle=this.hue;this.path(ctx,outline(a2,fs,fy));ctx.fill();
    this.drawFace(ctx);
    if(this.crown)this.drawCrown(ctx);
    drawHands(true);
    if(this.showProp&&this.prop)this.drawProp(ctx);
    if(this.badge)this.drawBadge(ctx);
    this.drawFx(ctx);
    ctx.restore()}
  drawFace(ctx){const r=this.r,sx=this.sx.x,sy=this.sy.x;const fb=r*(this.bevel*.48+this.lk.x*.22);const gx=fb+this.lk.x*r*.16,gy=this.lk.y*r*.19+r*.02;
    ctx.lineCap='round';ctx.lineJoin='round';let e=this.expr;if((e==='open'||e==='focus')&&this.blink>0)e='blinkx';
    const thick=Math.max(1.6,r*.11);
    for(const s of[-1,1]){const[ex,ey]=this.tf(gx+s*r*.29,gy);const sw=r*.35*sx*(e==='wide'?1.12:1),sh=r*(e==='focus'?.37:e==='wide'?.5:.44)*sy;
      ctx.strokeStyle=EYE;ctx.fillStyle=EYE;ctx.lineWidth=thick;ctx.beginPath();
      if(e==='happy'){const aw=r*.21,ah=r*.14;ctx.moveTo(ex-aw,ey+ah*.4+r*.04);ctx.lineTo(ex,ey-ah*.6+r*.04);ctx.lineTo(ex+aw,ey+ah*.4+r*.04);ctx.stroke();continue}
      if(e==='blinkx'){ctx.moveTo(ex-r*.13,ey);ctx.lineTo(ex+r*.13,ey);ctx.stroke();continue}
      if(e==='closed'){ctx.arc(ex,ey-r*.06,r*.14,Math.PI*.18,Math.PI*.82);ctx.stroke();continue}
      if(e==='squeeze'){ctx.moveTo(ex-s*r*.13,ey-r*.12);ctx.lineTo(ex+s*r*.09,ey);ctx.lineTo(ex-s*r*.13,ey+r*.12);ctx.stroke();continue}
      if(e==='x'){const q=r*.12;ctx.moveTo(ex-q,ey-q);ctx.lineTo(ex+q,ey+q);ctx.moveTo(ex+q,ey-q);ctx.lineTo(ex-q,ey+q);ctx.stroke();continue}
      if(e==='spiral'){ctx.lineWidth=Math.max(1.2,r*.06);ctx.arc(ex,ey,r*.13,0,TAU*.8);ctx.stroke();ctx.beginPath();ctx.arc(ex,ey,r*.06,0,TAU*.7);ctx.stroke();continue}
      if(e==='heart'){const hs=r*.14;ctx.fillStyle='#fff';ctx.moveTo(ex,ey+hs*.9);ctx.bezierCurveTo(ex-hs*1.6,ey-hs*.2,ex-hs*.6,ey-hs*1.4,ex,ey-hs*.4);ctx.bezierCurveTo(ex+hs*.6,ey-hs*1.4,ex+hs*1.6,ey-hs*.2,ex,ey+hs*.9);ctx.fill();continue}
      // voxel-square socket + dark pupil + catchlight
      ctx.roundRect(ex-sw/2,ey-sh/2,sw,sh,sw*.34);ctx.fill();
      const pw=sw*(e==='wide'?.38:.5),ph=sh*(e==='wide'?.42:.54);let px=ex+this.lk.x*sw*.29,py=ey+this.lk.y*sh*.24;if(e==='up'){py=ey-sh*.2;px+=sw*.08}
      ctx.fillStyle=PUPIL;ctx.beginPath();ctx.roundRect(px-pw/2,py-ph/2,pw,ph,pw*.38);ctx.fill();
      ctx.fillStyle='rgba(255,255,255,.93)';ctx.beginPath();ctx.arc(px-pw*.18,py-ph*.22,Math.max(1,pw*.28),0,TAU);ctx.fill();
      if(e==='flat'){ctx.fillStyle=this.hue;ctx.fillRect(ex-sw/2-1,ey-sh/2-1,sw+2,sh*.48)}
      if(e==='focus'||e==='worried'){ctx.strokeStyle=PUPIL;ctx.lineWidth=Math.max(1.2,r*.075);ctx.beginPath();const k=e==='worried'?-1:1;ctx.moveTo(ex-sw*.44,ey-sh*.66-s*k*r*.04);ctx.lineTo(ex+sw*.44,ey-sh*.66+s*k*r*.04);ctx.stroke()}
    }
    if(this.bl>.02){ctx.fillStyle=BLUSH;ctx.globalAlpha=this.alpha*Math.min(1,this.bl)*.55;for(const s of[-1,1]){const[bx,by]=this.tf(gx+s*r*.44,gy+r*.24);ctx.beginPath();ctx.roundRect(bx-r*.16,by-r*.09,r*.32,r*.18,r*.09);ctx.fill()}ctx.globalAlpha=this.alpha}
    if(this.mouth){const[mx,my]=this.tf(gx,gy+r*.3);ctx.strokeStyle=PUPIL;ctx.lineWidth=Math.max(1,r*.06);ctx.beginPath();
      if(this.mouth==='w'){ctx.moveTo(mx-r*.12,my-r*.02);ctx.quadraticCurveTo(mx-r*.06,my+r*.08,mx,my);ctx.quadraticCurveTo(mx+r*.06,my+r*.08,mx+r*.12,my-r*.02);ctx.stroke()}
      else if(this.mouth==='o'){ctx.arc(mx,my+r*.02,r*.06,0,TAU);ctx.stroke()}
      else if(this.mouth==='flat'){ctx.moveTo(mx-r*.08,my+r*.03);ctx.lineTo(mx+r*.08,my+r*.03);ctx.stroke()}}}
  drawCrown(ctx){const r=this.r,fb=r*(this.bevel*.48+this.lk.x*.22)*.6;const[cx,cy]=this.tf(fb,-r*.96-r*.02+this.off[54]*.6);const w=r*.62,h=r*.34;
    ctx.save();ctx.translate(cx,cy);ctx.rotate(-Math.atan(this.lean.x*.35)*.8);
    ctx.fillStyle='#FACC15';ctx.strokeStyle='#B7791F';ctx.lineWidth=Math.max(1,r*.035);ctx.lineJoin='round';
    ctx.beginPath();ctx.moveTo(-w/2,0);ctx.lineTo(-w/2,-h*.55);ctx.lineTo(-w*.25,-h*.2);ctx.lineTo(0,-h);ctx.lineTo(w*.25,-h*.2);ctx.lineTo(w/2,-h*.55);ctx.lineTo(w/2,0);ctx.closePath();ctx.fill();ctx.stroke();
    ctx.fillStyle='#fff8d6';for(const x of[-w/2,0,w/2]){ctx.beginPath();ctx.arc(x,x===0?-h:-h*.55,r*.045,0,TAU);ctx.fill()}
    ctx.restore()}
  drawBadge(ctx){const r=this.r;const[bx,by]=this.tf(r*.92,-r*.92);const br=Math.max(5,r*.3);ctx.fillStyle=this.badge==='done'?'#10B981':'#EF4444';ctx.strokeStyle='#fff';ctx.lineWidth=Math.max(1.4,r*.06);
    ctx.beginPath();ctx.arc(bx,by,br,0,TAU);ctx.fill();ctx.stroke();ctx.lineCap='round';ctx.beginPath();
    if(this.badge==='done'){ctx.moveTo(bx-br*.45,by);ctx.lineTo(bx-br*.1,by+br*.38);ctx.lineTo(bx+br*.5,by-br*.35);ctx.stroke()}
    else{ctx.moveTo(bx,by-br*.5);ctx.lineTo(bx,by+br*.12);ctx.stroke();ctx.fillStyle='#fff';ctx.beginPath();ctx.arc(bx,by+br*.48,ctx.lineWidth*.6,0,TAU);ctx.fill()}}
  drawProp(ctx){const r=this.r,[px,py]=this.tf(0,r*.62);const s=r*.3;ctx.save();ctx.translate(px,py);ctx.lineWidth=Math.max(1,r*.04);
    ctx.strokeStyle='#111';ctx.fillStyle='#fff';
    switch(this.prop){
      case 'cube':ctx.beginPath();ctx.moveTo(0,-s);ctx.lineTo(s*.9,-s*.5);ctx.lineTo(s*.9,s*.5);ctx.lineTo(0,s);ctx.lineTo(-s*.9,s*.5);ctx.lineTo(-s*.9,-s*.5);ctx.closePath();ctx.fill();ctx.stroke();ctx.beginPath();ctx.moveTo(-s*.9,-s*.5);ctx.lineTo(0,0);ctx.lineTo(s*.9,-s*.5);ctx.moveTo(0,0);ctx.lineTo(0,s);ctx.stroke();break;
      case 'bone':ctx.beginPath();ctx.moveTo(-s,0);ctx.lineTo(0,-s*.35);ctx.lineTo(s,0);ctx.lineTo(0,s*.35);ctx.closePath();ctx.fill();ctx.stroke();ctx.beginPath();ctx.arc(-s,0,s*.18,0,TAU);ctx.arc(s,0,s*.18,0,TAU);ctx.fill();ctx.stroke();break;
      case 'brush':ctx.beginPath();ctx.roundRect(-s*.15,-s,s*.3,s*1.3,3);ctx.fill();ctx.stroke();ctx.fillStyle='#111';ctx.beginPath();ctx.moveTo(-s*.3,s*.3);ctx.quadraticCurveTo(0,s*1.2,s*.3,s*.3);ctx.fill();break;
      case 'key':ctx.beginPath();ctx.moveTo(0,-s*.7);ctx.lineTo(s*.7,0);ctx.lineTo(0,s*.7);ctx.lineTo(-s*.7,0);ctx.closePath();ctx.fillStyle='#FACC15';ctx.fill();ctx.stroke();break;
      case 'slider':ctx.beginPath();ctx.moveTo(-s,0);ctx.lineTo(s,0);ctx.stroke();ctx.beginPath();ctx.arc(s*.25,0,s*.28,0,TAU);ctx.fill();ctx.stroke();break;
      case 'sphere':{const g=ctx.createRadialGradient(-s*.3,-s*.3,1,0,0,s*.8);g.addColorStop(0,'#fff');g.addColorStop(1,'#9aa');ctx.fillStyle=g;ctx.beginPath();ctx.arc(0,0,s*.75,0,TAU);ctx.fill();ctx.stroke();break}
      case 'code':ctx.font='700 '+Math.round(s*1.1)+'px Consolas,monospace';ctx.fillStyle='#111';ctx.textAlign='center';ctx.textBaseline='middle';ctx.fillText('</>',0,0);break;
    }ctx.restore()}
  drawFx(ctx){const r=this.r;ctx.textAlign='center';ctx.textBaseline='middle';
    for(const p of this.fx){const a=1-p.age/p.life;ctx.globalAlpha=this.alpha*a;
      if(p.type==='heart'){const s=r*.13;ctx.fillStyle='#FF5C8A';ctx.beginPath();ctx.moveTo(p.x,p.y+s*.9);ctx.bezierCurveTo(p.x-s*1.6,p.y-s*.2,p.x-s*.6,p.y-s*1.4,p.x,p.y-s*.4);ctx.bezierCurveTo(p.x+s*.6,p.y-s*1.4,p.x+s*1.6,p.y-s*.2,p.x,p.y+s*.9);ctx.fill()}
      else if(p.type==='z'){ctx.fillStyle='#777';ctx.font='italic 700 '+Math.round(r*.3*(1+p.age*.4))+'px Georgia';ctx.fillText('z',p.x+p.age*r*.4,p.y)}
      else if(p.type==='purr'){ctx.strokeStyle='#999';ctx.lineWidth=Math.max(1,r*.03);ctx.beginPath();ctx.moveTo(p.x,p.y);for(let i=1;i<5;i++){const xx=p.x+i*r*.1;ctx.quadraticCurveTo(xx-r*.05,p.y+(i%2?-1:1)*r*.06,xx,p.y)}ctx.stroke()}
      else if(p.type==='anger'){ctx.strokeStyle='#EF4444';ctx.lineWidth=Math.max(1.4,r*.05);const s=r*.12,x=r*.8,y=-this.ry*2;ctx.beginPath();for(const[dx,dy]of[[-1,-1],[1,-1],[-1,1],[1,1]]){ctx.moveTo(x+dx*s*.35,y+dy*s);ctx.quadraticCurveTo(x+dx*s*.35,y+dy*s*.35,x+dx*s,y+dy*s*.35)}ctx.stroke()}
      else if(p.type==='spark'){ctx.fillStyle='#FACC15';ctx.beginPath();const s=r*.09;ctx.moveTo(p.x,p.y-s*2);ctx.quadraticCurveTo(p.x,p.y,p.x+s*2,p.y);ctx.quadraticCurveTo(p.x,p.y,p.x,p.y+s*2);ctx.quadraticCurveTo(p.x,p.y,p.x-s*2,p.y);ctx.quadraticCurveTo(p.x,p.y,p.x,p.y-s*2);ctx.fill()}
      else if(p.type==='pixel'){ctx.fillStyle=lighten(this.hue,40);const s=r*.1;ctx.fillRect(p.x-s/2,p.y-s/2,s,s)}
      else if(p.type==='sweat'){ctx.fillStyle='#7cc7ff';ctx.beginPath();ctx.ellipse(r*.95,-this.ry*1.7+p.age*r*.5,r*.06,r*.1,0,0,TAU);ctx.fill()}
    }ctx.globalAlpha=this.alpha}
  hit(px,py){const[cx,cy]=this.center();const dx=(px-cx)/this.sx.x,dy=(py-cy)/this.sy.x;const th=Math.atan2(dy,dx);const d=Math.hypot(dx,dy);return{inside:d<this.R(th),d,th,R:this.R(th),dx:px-cx,dy:py-cy}}
}

function drawEdgeTab(ctx,cx,y,w,h,color,fillet=10){ctx.fillStyle=color;ctx.beginPath();const x0=cx-w/2,x1=cx+w/2;
  ctx.moveTo(x0-fillet,y);ctx.quadraticCurveTo(x0,y,x0,y-fillet);ctx.lineTo(x0,y-h+12);ctx.quadraticCurveTo(x0,y-h,x0+12,y-h);ctx.lineTo(x1-12,y-h);ctx.quadraticCurveTo(x1,y-h,x1,y-h+12);ctx.lineTo(x1,y-fillet);ctx.quadraticCurveTo(x1,y,x1+fillet,y);ctx.closePath();ctx.fill()}

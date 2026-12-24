#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <fstream>
#include <iostream>
#include <map>
#include <vector>
using namespace std;
struct Row{long long now,mat; int t,y,w,d[2],tie[2],q[2],id,ok;};
struct Stat{double n=0,y=0;void add(double x){++n;y+=x;}};
struct Law{
 int n=0,c[3]={}; map<int,array<Stat,4>> h;
 void add(int d,int t,double y){n++;c[t]++;if(d>0){auto &r=h[d];r[t].add(y);r[3].add(y);}}
};
struct A{double a=0,r=0,p=0,m=0,j=0,g=0,full=0,last=0;};
struct XY {double p=0,m=0,j=0;};
struct Curve{
 vector<int>x;vector<double>p,m,j,g;vector<vector<int>> st;double width;
 int better(int a,int b) const{return g[b]>g[a]+1e-10?b:a;}
 Curve(const Law&L,int t,double w,bool range):width(w){
  double z=sqrt(L.n),den=L.c[t]+z;
  x.push_back(0);p.push_back(0);m.push_back(0);j.push_back(0);
  for(auto &[d,s]:L.h){
   x.push_back(d);double mass=(s[t].n+s[3].n/z)/den;
   p.push_back(mass);m.push_back(d*mass);j.push_back((s[t].y+s[3].y/z)/den);
  }
  double tail=0,jtail=0;int n=x.size();g.resize(n);
  for(int i=n-1;i>=0;i--){
   double a=p[i],b=j[i];p[i]=tail;
   m[i]=(i+1<n?m[i+1]+(x[i+1]-x[i])*tail:0);
   j[i]=(i+1<n?j[i+1]+(x[i+1]-x[i])*jtail:0);
   tail+=a;jtail+=b;
  }
  for(int i=0;i<n;i++)g[i]=-w*m[i]-j[i];
  if(range){
   st.push_back(vector<int>(n));for(int i=0;i<n;i++)st[0][i]=i;
   for(int l=1;2*l<=n;l*=2){vector<int> v(n-2*l+1);for(int i=0;i+2*l<=n;i++)v[i]=better(st.back()[i],st.back()[i+l]);st.push_back(move(v));}
  }
 }
 int idx(int u)const{return int(upper_bound(x.begin(),x.end(),u)-x.begin())-1;}
 XY at(int u)const{int i=idx(u);if(i+1==(int)x.size())return {};
  double f=(u-x[i])/double(x[i+1]-x[i]);return {p[i],m[i]+f*(m[i+1]-m[i]),j[i]+f*(j[i+1]-j[i])};}
 A query(int a,int r)const{
  auto l=at(a),b=at(a+r),k=at(a+r-1);
  double f=l.m-b.m,dy=l.j-b.j;
  return {double(a),double(r),l.p,f,dy,width*f+dy,k.p,width*k.p+k.j-b.j};
 }
 A best(int a,int cap)const{
  if(a>=x.back())return {};
  A v=query(a,14);
  auto test=[&](int b){auto u=query(a,b-a);if(u.g>v.g+1e-9||(abs(u.g-v.g)<1e-9&&u.r<v.r))v=u;};
  if(cap>14){
   int l=idx(a+14)+1,r=idx(a+cap);
   if(l<=r){int k=31-__builtin_clz(r-l+1);test(x[better(st[k][l],st[k][r+1-(1<<k)])]);}
   test(a+cap);
  }
  return v.g>1e-9?v:A{};
 }
 A freebest(int Q,int cap)const{
  A v=best(0,cap);auto test=[&](int a){A b=best(a,cap);
   if(b.g>v.g+1e-9||(abs(b.g-v.g)<1e-9&&make_pair(b.r,b.a)<make_pair(v.r,v.a)))v=b;};
  test(Q);
  for(int d:x){if(d>Q+cap)break;for(int a:{d,d-14,d-cap})if(a>0&&a<Q)test(a);}
  return v;
 }
};
int main(int argc,char**argv){
 if(argc==1){
  for(int i=0;i<250;i++){Law l;for(int d=0;d<35;d++)l.add((i*71+d*d)%71,d%3,((i+31*d)%17)-8);
   Curve c(l,i%3,0.5+(i%5),true);int Q=i%60;
   for(int cap:{14,23,90}){double best=0;for(int a=0;a<=Q;a++)for(int r=14;r<=cap;r++)best=max(best,c.query(a,r).g);
    assert(abs(best-c.freebest(Q,cap).g)<1e-7);}
  }cout<<"750 exact searches OK\n";return 0;
 }
 string k=argv[1];ifstream in("input"+k);vector<Row> v;Row r;
 while(in>>r.now>>r.mat>>r.t>>r.y>>r.w>>r.d[0]>>r.d[1]>>r.tie[0]>>r.tie[1]>>r.q[0]>>r.q[1]>>r.id>>r.ok)v.push_back(r);
 ofstream out("raw"+k,ios::binary);
 for(int s=0;s<2;s++){
  int n=0;Law all;map<int,Law> by,tail;
  for(auto &a:v){
   while(n<(int)v.size()&&v[n].mat<a.now){auto &b=v[n++];double y=(1-2*s)*b.y*.5;
    all.add(b.d[s],b.t,y);by[b.w].add(b.d[s],b.t,y);tail[b.w].add(max(0,b.d[s]-b.q[s]),b.t,y);}
   if(!a.ok)continue;
   assert(all.n);int q=a.q[s];
   auto put=[&](A b){out.write((char*)&b,sizeof b);};
   for(int model=0;model<3;model++){
    auto &l=model==0?all:model==1?by[a.w]:tail[a.w];Curve c(l,a.t,a.w*.5,true);
    if(model==0)for(int u:{0,14,100,1000,5000,10000,50000,q/2,q})for(int size:{14,100,1000})put(c.query(u,size));
    for(int cap:{14,100,1000,20000000}){
     if(model<2){put(c.best(0,cap));put(c.best(q,cap));put(c.freebest(q,cap));}
     else{auto b=c.best(0,cap);if(b.r)b.a=q;put(b);}
    }
   }
  }
 }
}

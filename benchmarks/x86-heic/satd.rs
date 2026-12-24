use std::{hint::black_box,time::Instant};
#[inline(never)]
pub fn pairs(from: &[i16; 64], to: &mut [i16; 64]) {
    for i in 0..32 { let (a, b) = (from[2 * i], from[2 * i + 1]); to[i] = a + b; to[i + 32] = a - b; }
}
#[inline(never)]
pub fn halves(from: &[i16; 64], to: &mut [i16; 64]) {
    let (a, b) = from.split_at(32);
    for ((to, a), b) in to.as_chunks_mut::<2>().0.iter_mut().zip(a).zip(b) { *to = [a + b, a - b]; }
}
#[inline(never)]
pub fn eight(from: &[i16; 64], to: &mut [i16; 64]) {
    let (a, b) = from.split_at(32);
    for ((to, a), b) in to.as_chunks_mut::<16>().0.iter_mut().zip(a.as_chunks::<8>().0).zip(b.as_chunks::<8>().0) {
        for i in 0..8 { to[2*i]=a[i]+b[i]; to[2*i+1]=a[i]-b[i]; }
    }
}
#[inline(never)]
pub fn sum_pairs(buffer:&[i16;64])->u32{ let sum:u32=buffer.as_chunks::<2>().0.iter().map(|[a, b]| u32::from(a.unsigned_abs().max(b.unsigned_abs()))).sum(); (sum+2)>>2 }
#[inline(never)]
pub fn sum_halves(buffer:&[i16;64])->u32{ let (a, b) = buffer.split_at(32);
    let larger = |(a, b): (&i16, &i16)| i32::from(a.abs().max(b.abs()));
    let sum: i32 = a.iter().zip(b).map(larger).sum(); (sum as u32 + 2) >> 2 }
#[inline(never)]
pub fn sum_u(buffer:&[i16;64])->u32{ let (a, b) = buffer.split_at(32); let mut sum=0u32; for i in 0..32 { sum+=u32::from(a[i].unsigned_abs().max(b[i].unsigned_abs())); } (sum+2)>>2 }
#[inline(never)]
pub fn sum_16(buffer:&[i16;64])->u32{ let (a, b) = buffer.split_at(32); let mut sum=[0u16;8]; for k in 0..4 { for i in 0..8 { sum[i]+=a[8*k+i].unsigned_abs().max(b[8*k+i].unsigned_abs()); } } (sum.iter().map(|&s|u32::from(s)).sum::<u32>()+2)>>2 }
#[inline(never)]
pub fn two(from: &[i16; 64], to: &mut [i16; 64]) {
    let (a, b) = from.split_at(32);
    for ((to, a), b) in to.as_chunks_mut::<16>().0.iter_mut().zip(a.as_chunks::<8>().0).zip(b.as_chunks::<8>().0) {
        let s:[i16;8]=std::array::from_fn(|i|a[i]+b[i]); let d:[i16;8]=std::array::from_fn(|i|a[i]-b[i]);
        for i in 0..4 { to[2*i]=s[i]; to[2*i+1]=d[i]; }
        for i in 4..8 { to[2*i]=s[i]; to[2*i+1]=d[i]; }
    }
}
fn main(){
    let mut seed=3u32; let x:[i16;64]=std::array::from_fn(|_|{seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);((seed>>16)%511) as i16-255});
    for _ in 0..3 {
    for (n,f) in [("pairs",pairs as fn(&_,&mut _)),("halves",halves),("eight",eight),("two",two)] { let (mut b,mut t)=(x,[0;64]);
        let c=Instant::now(); for _ in 0..10_000_000 { let f=black_box(f); f(&b,&mut t); f(&t,&mut b); } print!("{n} {:.2} ns  {}",c.elapsed().as_secs_f64()*50.0,b[0]&1); }
    println!();
    for (n,f) in [("s_pairs",sum_pairs as fn(&_)->_),("s_halves",sum_halves),("s_u",sum_u),("s_16",sum_16)] {
        let c=Instant::now(); let mut r=0; for _ in 0..20_000_000 { r+=black_box(f)(black_box(&x))&1; } print!("{n} {:.2} ns {} ",c.elapsed().as_secs_f64()*50.0,r&1); } 
    println!(); }
}

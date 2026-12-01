//! Indicators over close prices / bars. Every function returns one value per input bar, `NaN`
//! until the indicator has enough history (same convention as MT5's buffers).

pub fn sma(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 {
        return out;
    }
    let mut sum = 0.0;
    for i in 0..x.len() {
        sum += x[i];
        if i >= n {
            sum -= x[i - n];
        }
        if i + 1 >= n {
            out[i] = sum / n as f64;
        }
    }
    out
}

/// EMA seeded with the SMA of the first `n` values (MT5 style).
pub fn ema(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 || x.len() < n {
        return out;
    }
    let k = 2.0 / (n as f64 + 1.0);
    let mut e = x[..n].iter().sum::<f64>() / n as f64;
    out[n - 1] = e;
    for i in n..x.len() {
        e = x[i] * k + e * (1.0 - k);
        out[i] = e;
    }
    out
}

/// (middle, upper, lower)
pub fn bollinger(x: &[f64], n: usize, k: f64) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mid = sma(x, n);
    let mut up = vec![f64::NAN; x.len()];
    let mut lo = vec![f64::NAN; x.len()];
    for i in 0..x.len() {
        if mid[i].is_nan() {
            continue;
        }
        let w = &x[i + 1 - n..=i];
        let var = w.iter().map(|v| (v - mid[i]).powi(2)).sum::<f64>() / n as f64;
        up[i] = mid[i] + k * var.sqrt();
        lo[i] = mid[i] - k * var.sqrt();
    }
    (mid, up, lo)
}

/// Wilder's RSI.
pub fn rsi(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 || x.len() <= n {
        return out;
    }
    let (mut g, mut l) = (0.0, 0.0);
    for i in 1..=n {
        let d = x[i] - x[i - 1];
        if d > 0.0 { g += d } else { l -= d }
    }
    g /= n as f64;
    l /= n as f64;
    let val = |g: f64, l: f64| if l == 0.0 { if g == 0.0 { 50.0 } else { 100.0 } } else { 100.0 - 100.0 / (1.0 + g / l) };
    out[n] = val(g, l);
    for i in n + 1..x.len() {
        let d = x[i] - x[i - 1];
        g = (g * (n - 1) as f64 + d.max(0.0)) / n as f64;
        l = (l * (n - 1) as f64 + (-d).max(0.0)) / n as f64;
        out[i] = val(g, l);
    }
    out
}

/// (macd, signal, histogram) with the usual 12/26/9.
pub fn macd(x: &[f64], fast: usize, slow: usize, signal: usize) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let (f, s) = (ema(x, fast), ema(x, slow));
    let line: Vec<f64> = f.iter().zip(&s).map(|(a, b)| a - b).collect();
    let first = line.iter().position(|v| !v.is_nan()).unwrap_or(line.len());
    let mut sig = vec![f64::NAN; x.len()];
    let tail = ema(&line[first..], signal);
    sig[first..].copy_from_slice(&tail);
    let hist = line.iter().zip(&sig).map(|(a, b)| a - b).collect();
    (line, sig, hist)
}

/// Wilder's ATR from (high, low, close).
pub fn atr(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let len = c.len();
    let mut out = vec![f64::NAN; len];
    if n == 0 || len <= n {
        return out;
    }
    let tr: Vec<f64> = (0..len).map(|i| if i == 0 { h[0] - l[0] } else { (h[i] - l[i]).max((h[i] - c[i - 1]).abs()).max((l[i] - c[i - 1]).abs()) }).collect();
    let mut a = tr[1..=n].iter().sum::<f64>() / n as f64;
    out[n] = a;
    for i in n + 1..len {
        a = (a * (n - 1) as f64 + tr[i]) / n as f64;
        out[i] = a;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }
    #[test]
    fn basics() {
        let x = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert!(sma(&x, 3)[1].is_nan());
        assert!(close(sma(&x, 3)[4], 4.0));
        let e = ema(&x, 3);
        assert!(close(e[2], 2.0) && close(e[3], 3.0) && close(e[4], 4.0));
        let (m, u, l) = bollinger(&[2.0, 2.0, 2.0], 3, 2.0);
        assert!(close(m[2], 2.0) && close(u[2], 2.0) && close(l[2], 2.0));
        assert!(close(rsi(&x, 3)[4], 100.0)); // only gains
        let down: Vec<f64> = x.iter().rev().cloned().collect();
        assert!(close(rsi(&down, 3)[4], 0.0));
        let a = atr(&[2.0, 3.0, 4.0, 5.0], &[1.0, 2.0, 3.0, 4.0], &[1.5, 2.5, 3.5, 4.5], 2);
        assert!(close(a[2], 1.5) && close(a[3], 1.5));
        let (line, sig, _) = macd(&(0..60).map(|i| i as f64).collect::<Vec<_>>(), 12, 26, 9);
        assert!(line[24].is_nan() && !line[25].is_nan() && !sig[33].is_nan());
    }
}

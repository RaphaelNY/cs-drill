use std::collections::HashSet;

pub fn ngram_set(s: &str, n: usize) -> HashSet<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < n {
        return [s.to_string()].into_iter().collect();
    }
    (0..=chars.len() - n)
        .map(|i| chars[i..i + n].iter().collect())
        .collect()
}

pub fn jaccard_sets(ga: &HashSet<String>, gb: &HashSet<String>) -> f64 {
    if ga.is_empty() && gb.is_empty() {
        return 0.0;
    }
    let (small, large) = if ga.len() <= gb.len() {
        (ga, gb)
    } else {
        (gb, ga)
    };
    let inter = small.iter().filter(|g| large.contains(*g)).count() as f64;
    let union = (ga.len() + gb.len()) as f64 - inter;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

pub fn jaccard_ngram(a: &str, b: &str, n: usize) -> f64 {
    jaccard_sets(&ngram_set(a, n), &ngram_set(b, n))
}

#[cfg(test)]
mod tests {
    use super::jaccard_ngram;

    #[test]
    fn jaccard_basic() {
        assert!(jaccard_ngram("下列关于宪法的说法", "下列关于宪法的表述", 3) > 0.5);
        assert_eq!(jaccard_ngram("aaaa", "aaaa", 3), 1.0);
        assert_eq!(jaccard_ngram("甲乙丙", "丁戊己", 3), 0.0);
    }
}

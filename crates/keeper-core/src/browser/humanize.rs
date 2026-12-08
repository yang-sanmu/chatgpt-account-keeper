//! 拟人化停顿与多轮对话提示词模板（对齐 `src/humanize.js`）。

use rand::Rng;

pub fn random_int(min: u64, max: u64) -> u64 {
    if max <= min {
        return min;
    }
    rand::rng().random_range(min..=max)
}

pub fn typing_delay_ms() -> u64 {
    random_int(35, 110)
}

pub fn round_pause_ms() -> u64 {
    let mut rng = rand::rng();
    if rng.random::<f64>() < 0.1 {
        rng.random_range(20_000..=70_000)
    } else {
        rng.random_range(4_000..=15_000)
    }
}

pub fn pre_send_pause_ms() -> u64 {
    random_int(250, 900)
}

pub fn build_first_prompt(topic: &str, need_next: bool) -> String {
    let topic = topic.trim();
    if !need_next {
        return format!("请你围绕「{topic}」给我做一个清晰、有条理的介绍。");
    }
    format!(
        "请你围绕「{topic}」给我做一个清晰、有条理的介绍。\n\n在回答的最后，请另起一行按如下固定格式给出一个最值得继续深入的追问（只要一个，简洁自然，不要编号）：\n【下一问：你的追问内容】"
    )
}

pub fn build_followup_prompt(question: &str, need_next: bool) -> String {
    let question = question.trim();
    if !need_next {
        return question.to_string();
    }
    format!(
        "{question}\n\n回答完之后，请在末尾另起一行按同样格式给出下一个值得继续追问的问题：\n【下一问：你的追问内容】"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_templates_and_pause_bounds_match_spec() {
        let p1 = build_first_prompt("Rust 异步调度", true);
        assert!(p1.contains("Rust 异步调度"));
        assert!(p1.contains("【下一问：你的追问内容】"));

        let p2 = build_first_prompt("Rust 异步调度", false);
        assert!(!p2.contains("【下一问："));

        let f1 = build_followup_prompt("请展开讲讲 Pin", true);
        assert!(f1.contains("【下一问：你的追问内容】"));
        assert_eq!(
            build_followup_prompt("  请展开讲讲 Pin  ", false),
            "请展开讲讲 Pin"
        );

        for _ in 0..50 {
            let t = typing_delay_ms();
            assert!((35..=110).contains(&t));
            let ps = pre_send_pause_ms();
            assert!((250..=900).contains(&ps));
            let rp = round_pause_ms();
            assert!((4_000..=70_000).contains(&rp));
        }
    }
}

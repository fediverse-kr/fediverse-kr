//! Small, explicit examples, not an ActivityPub implementation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Chapter {
    Basics,
    Delivery,
    Visibility,
    Boundaries,
    Find,
    Moving,
}

impl Chapter {
    pub const ALL: [Self; 6] = [
        Self::Basics,
        Self::Delivery,
        Self::Visibility,
        Self::Boundaries,
        Self::Find,
        Self::Moving,
    ];
    pub fn slug(self) -> &'static str {
        match self {
            Self::Basics => "",
            Self::Delivery => "delivery",
            Self::Visibility => "visibility",
            Self::Boundaries => "boundaries",
            Self::Find => "find",
            Self::Moving => "moving",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Basics => "연합우주란?",
            Self::Delivery => "글이 가는 곳",
            Self::Visibility => "공개 범위",
            Self::Boundaries => "뮤트와 차단",
            Self::Find => "친구 찾기",
            Self::Moving => "계정 이사",
        }
    }
    pub fn index(self) -> usize {
        match self {
            Self::Basics => 0,
            Self::Delivery => 1,
            Self::Visibility => 2,
            Self::Boundaries => 3,
            Self::Find => 4,
            Self::Moving => 5,
        }
    }
}

pub struct Beat {
    pub title: &'static str,
    pub line: &'static str,
    pub action: &'static str,
}
pub const BASICS: [Beat; 5] = [
    Beat {
        title: "둘은 같은 서버를\n쓸까요?",
        line: "슈나가 같이 산책할 사람을 찾자 페트리샤가 답글을 달았어요.",
        action: "두 사람의 서버 보기",
    },
    Beat {
        title: "두 사람은\n다른 곳에 가입했어요",
        line:
            "슈나는 멍멍.개집, 페트리샤는 냥냥.타워 회원이에요. 두 서버가 글과 답글을 주고받았어요.",
        action: "계정 주소 보기",
    },
    Beat {
        title: "주소를 보면\n어느 서버인지 알아요",
        line: "@patricia@cat.tower에서 patricia는 아이디, cat.tower는 가입한 서버예요.",
        action: "블로그 댓글 보기",
    },
    Beat {
        title: "SNS 답글이\n블로그 댓글로",
        line: "슈나가 홈에서 곰국의 글에 답했어요. 연합 기능을 켠 곰국의 블로그에 댓글이 달렸어요.",
        action: "연합우주란?",
    },
    Beat {
        title: "이렇게 연결된 곳이\n연합우주예요",
        line: "서로 다른 운영자가 맡은 서버들이 공통 규칙에 따라 글과 답글을 주고받아요.",
        action: "처음 장면으로",
    },
];
pub fn beats(chapter: Chapter) -> &'static [Beat] {
    match chapter {
        Chapter::Delivery => &[
            Beat {
                title: "공개 글은 모두의\n홈에 뜰까요?",
                line: "슈나가 산책할 사람을 찾는 글을 공개로 올렸어요. 먼저 슈나의 서버에 글이 생겨요.",
                action: "팔로워의 홈 보기",
            },
            Beat {
                title: "팔로우하면\n홈에 떠요",
                line: "페트리샤가 슈나를 팔로우해요. 그래서 슈나의 서버가 냥냥.타워로 글을 보내요.",
                action: "팔로우하지 않은 사람의 홈 보기",
            },
            Beat {
                title: "필름의 홈에는\n글이 안 보여요",
                line: "필름이 쓰는 서버에는 슈나의 팔로워가 없어요. 그래서 이 글은 배달되지 않았어요.",
                action: "글 주소 열기",
            },
            Beat {
                title: "글 주소를 열면\n읽을 수 있어요",
                line: "필름도 공개 글의 주소를 알면 홈에 뜨지 않은 글을 읽을 수 있어요.",
                action: "처음 장면으로",
            },
        ],
        Chapter::Visibility => &[
            Beat {
                title: "공개 글은 누구나\n읽을 수 있어요",
                line: "슈나를 팔로우한 페트리샤도, 팔로우하지 않은 골댕도 글을 열어 볼 수 있어요.",
                action: "팔로워에게만 쓴다면?",
            },
            Beat {
                title: "팔로워에게만\n보내면요?",
                line: "다른 서버의 페트리샤는 볼 수 있지만, 같은 서버의 골댕은 슈나를 팔로우하지 않아 못 봐요.",
                action: "조용한 공개 보기",
            },
            Beat {
                title: "조용한 공개도\n비밀 글은 아니에요",
                line: "공개 목록에는 나오지 않아도 주소를 아는 사람은 글을 읽을 수 있어요.",
                action: "처음 장면으로",
            },
        ],
        Chapter::Find => &[
            Beat {
                title: "친구 주소를\n내 서버에서 검색해요",
                line: "슈나가 멍멍.개집 검색창에 친구의 전체 주소인 @patricia@cat.tower를 입력해요.",
                action: "팔로우 요청 보기",
            },
            Beat {
                title: "프로필에서\n팔로우를 눌러요",
                line: "페트리샤는 팔로우 요청을 직접 승인해요. 수락할 때까지 기다려요.",
                action: "수락한 다음 보기",
            },
            Beat {
                title: "이제 내 홈에서\n친구 글을 읽어요",
                line: "슈나는 냥냥.타워에 가입하지 않고도 멍멍.개집에서 페트리샤의 새 글을 봐요.",
                action: "처음 장면으로",
            },
        ],
        Chapter::Moving => &[
            Beat {
                title: "옮겨 갈 서버에\n먼저 가입해요",
                line: "슈나가 냥냥.타워에 새 계정을 만들었어요. 멍멍.개집의 옛 계정은 아직 필요해요.",
                action: "두 계정 연결하기",
            },
            Beat {
                title: "새 계정에 옛 주소를\n등록해요",
                line: "그런 다음 옛 계정으로 돌아가 새 주소를 입력하고 이사를 시작해요.",
                action: "이사 후 확인하기",
            },
            Beat {
                title: "예전 글은\n옛 계정에 남아요",
                line: "이사를 지원하는 서버의 팔로워는 새 계정으로 옮겨 오지만, 게시물은 따라오지 않아요.",
                action: "처음 장면으로",
            },
        ],
        _ => &[
            Beat {
                title: "뮤트하면 내 홈에서\n글이 사라져요",
                line: "슈나가 페트리샤를 뮤트했어요. 팔로우는 그대로고 골댕의 화면도 바뀌지 않아요.",
                action: "계정 차단과 비교하기",
            },
            Beat {
                title: "차단하면 서로의\n팔로우가 끊겨요",
                line: "슈나가 페트리샤를 차단해도 골댕은 여전히 페트리샤를 팔로우해요.",
                action: "서버 차단과 비교하기",
            },
            Beat {
                title: "서버끼리 연결을\n끊으면요?",
                line: "멍멍.개집 운영자가 냥냥.타워를 차단하면 슈나와 골댕 모두 그 서버의 새 글을 받지 못해요.",
                action: "처음 장면으로",
            },
        ],
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Visibility {
    Public,
    Followers,
    Quiet,
}
pub fn can_read(scope: Visibility, follows: bool) -> bool {
    // This example has no mentions and assumes cooperating, connected servers.
    scope != Visibility::Followers || follows
}
#[derive(Clone, Copy, PartialEq)]
pub enum Boundary {
    Mute,
    Block,
    Suspend,
}
pub fn shows_remote_post(boundary: Boundary, is_actor: bool) -> bool {
    boundary != Boundary::Suspend && !is_actor
}
pub fn keeps_follow(boundary: Boundary, is_actor: bool) -> bool {
    boundary == Boundary::Mute || (!is_actor && boundary != Boundary::Suspend)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basics_links_the_same_reply_to_two_servers_and_a_searchable_address() {
        assert!(BASICS[0].line.contains("페트리샤") && BASICS[0].line.contains("슈나"));
        assert!(BASICS[1].line.contains("멍멍.개집") && BASICS[1].line.contains("냥냥.타워"));
        assert!(BASICS[2].line.contains("@patricia@cat.tower"));
        assert!(BASICS[4].title.contains("연합우주"));
        assert!(BASICS[4].line.contains("서버") && BASICS[4].line.contains("규칙"));
    }

    #[test]
    fn restricted_example_is_about_relationship_not_site() {
        assert!(!can_read(Visibility::Followers, false));
        assert!(can_read(Visibility::Followers, true));
        assert!(can_read(Visibility::Quiet, false));
        assert!(can_read(Visibility::Public, false));
    }
    #[test]
    fn own_boundary_does_not_change_neighbors() {
        for mode in [Boundary::Mute, Boundary::Block] {
            assert!(!shows_remote_post(mode, true));
            assert!(shows_remote_post(mode, false));
        }
        assert!(keeps_follow(Boundary::Mute, true));
        assert!(!keeps_follow(Boundary::Block, true));
        assert!(keeps_follow(Boundary::Block, false));
    }
    #[test]
    fn suspend_scope_includes_neighbor() {
        for actor in [false, true] {
            assert!(!shows_remote_post(Boundary::Suspend, actor));
            assert!(!keeps_follow(Boundary::Suspend, actor));
        }
    }
    #[test]
    fn delivery_teaches_relationship_delivery_before_url_fetching() {
        let story = beats(Chapter::Delivery);

        assert_eq!(story.len(), 4);
        assert!(story[0].line.contains("슈나의 서버"));
        assert!(story[1].line.contains("팔로우") && story[1].line.contains("서버"));
        assert!(story[2].line.contains("필름") && story[2].line.contains("배달"));
        assert!(story[3].title.contains("주소"));
        assert!(story[3].line.contains("공개 글"));
    }
    #[test]
    fn every_followup_has_short_scroll_beats_and_a_unique_route() {
        let mut slugs = std::collections::HashSet::new();
        for chapter in Chapter::ALL {
            assert!(slugs.insert(chapter.slug()));
            if chapter == Chapter::Basics {
                continue;
            }
            assert!((3..=4).contains(&beats(chapter).len()));
            assert!(beats(chapter)
                .iter()
                .all(|b| !b.title.is_empty() && b.line.chars().count() <= 60));
        }
    }
}

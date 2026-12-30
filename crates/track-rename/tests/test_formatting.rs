//! Integration tests for artist, title, album, and genre formatting, and for reading tags from a file name.
//!
//! Each table documents the formatting rules with realistic names,
//! and every fixed formatting problem adds the case that reproduced it.

use track_rename::formatting;
use track_rename::genre;
use track_rename::utils;

static BALANCE_PARENTHESES_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Janet Jackson",
        correct_artist: "Janet Jackson",
        title: "If (Kaytranada Edition (Live Set Version)",
        correct_title: "If (Kaytranada Edition) (Live Set Version)",
    },
    FormattingTestData {
        artist: "Another Jackson",
        correct_artist: "Another Jackson",
        title: "If (Kaytranada Edition) (Live Set Version",
        correct_title: "If (Kaytranada Edition) (Live Set Version)",
    },
    FormattingTestData {
        artist: "Jackson 3",
        correct_artist: "Jackson 3",
        title: "If (Live Set Version",
        correct_title: "If (Live Set Version)",
    },
    FormattingTestData {
        artist: "Jackson 5",
        correct_artist: "Jackson 5",
        title: "If (Jes) Live Set Version)",
        correct_title: "If (Jes) (Live Set Version)",
    },
    FormattingTestData {
        artist: "Dynasty",
        correct_artist: "Dynasty",
        title: "Still In Love) (Dave Lee Original Vibe Mix)",
        correct_title: "Still In Love (Dave Lee Original Vibe Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix (Edit",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix (Edit))",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Extended Mix",
        correct_title: "Song (Extended Mix)",
    },
    FormattingTestData {
        artist: "Artist))",
        correct_artist: "Artist",
        title: "Song",
        correct_title: "Song",
    },
];

static FEAT_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Seige",
        correct_artist: "Seige feat. Busta Rhymes, Little Brother, Kurupt, Crooked I & Willie B",
        title: "Holla Remix (featuring Busta Rhymes, Little Brother, Kurupt, Crooked I, and Willie B)",
        correct_title: "Holla Remix",
    },
    FormattingTestData {
        artist: "Fanu & Ane Brun",
        correct_artist: "Fanu feat. Ane Brun",
        title: "Taivaita ja Tarinoita (feat. Ane Brun)",
        correct_title: "Taivaita ja Tarinoita",
    },
    FormattingTestData {
        artist: "Lakim",
        correct_artist: "Lakim feat. High Klassified",
        title: "The Abyss (feat. High Klassified)",
        correct_title: "The Abyss",
    },
    FormattingTestData {
        artist: "Rihanna feat. Drake",
        correct_artist: "Rihanna feat. Drake",
        title: "Whats My Name (Trayze Intro) feat. Drake",
        correct_title: "Whats My Name (Trayze Intro)",
    },
    FormattingTestData {
        artist: "Audiojack",
        correct_artist: "Audiojack feat. Kevin Knapp",
        title: "Stay Glued (Feat Kevin Knapp - Zds Remix)",
        correct_title: "Stay Glued (Zds Remix)",
    },
    FormattingTestData {
        artist: "Fatima Njai, Jerome Sydenham",
        correct_artist: "Jerome Sydenham feat. Fatima Njai",
        title: "Waiting For You (Club Remix feat. Fatima Njai)",
        correct_title: "Waiting For You (Club Remix)",
    },
    FormattingTestData {
        artist: "Mike Dunn & Riva Starr",
        correct_artist: "Riva Starr feat. Mike Dunn",
        title: "Feel The Heat feat. Mike Dunn (Extended Mix)",
        correct_title: "Feel The Heat (Extended Mix)",
    },
    FormattingTestData {
        artist: "DJ Chus & David Penn",
        correct_artist: "DJ Chus & David Penn feat. Concha Buika",
        title: "Will I (Discover Love - feat. Concha Buika - Mediterranean Club Mix)",
        correct_title: "Will I (Discover Love) (Mediterranean Club Mix)",
    },
    FormattingTestData {
        artist: "Furry Phreaks",
        correct_artist: "Furry Phreaks feat. Terra Deva",
        title: "Want Me (Like Water) (feat. Terra Deva - Charles Webster Club Mix 1 - 2013 Re-Edit)",
        correct_title: "Want Me (Like Water) (Charles Webster Club Mix 1) (2013 Re-Edit)",
    },
    FormattingTestData {
        artist: "Spiller & Sophie Ellis-Bextor",
        correct_artist: "Spiller feat. Sophie Ellis-Bextor",
        title: "Groovejet (If This Ain't Love) feat. Sophie Ellis-Bextor (Riva Starr Skylight Hard Dub)",
        correct_title: "Groovejet (If This Ain't Love) (Riva Starr Skylight Hard Dub)",
    },
    FormattingTestData {
        artist: "Daft Punk, Pharrell Williams & Nile Rodgers",
        correct_artist: "Daft Punk feat. Pharrell Williams & Nile Rodgers",
        title: "Get Lucky (Drumless Edition) (feat. Pharrell Williams and Nile Rodgers)",
        correct_title: "Get Lucky (Drumless Edition)",
    },
    FormattingTestData {
        artist: "DJ S.K.T, Iris Gold",
        correct_artist: "DJ S.K.T feat. Iris Gold",
        title: "4am In London (Feat. Iris Gold) (Harry Romero Extended Mix)",
        correct_title: "4am In London (Harry Romero Extended Mix)",
    },
    FormattingTestData {
        artist: "Major Lazer (feat. Laidback Luke & Ms. Dynamite)",
        correct_artist: "Major Lazer feat. Laidback Luke & Ms. Dynamite",
        title: "Sweat (Trayze Qh)",
        correct_title: "Sweat (Trayze Qh)",
    },
    FormattingTestData {
        artist: "Copyright",
        correct_artist: "Copyright feat. Mr. V & Miss Patty",
        title: "In Da Club (Shake Shit Up) (Feat. Mr. V & Miss Patty) (Copyright Main Mix)",
        correct_title: "In Da Club (Shake Shit Up) (Copyright Main Mix)",
    },
    FormattingTestData {
        artist: "Copyright, Miss Patty, Mr. V",
        correct_artist: "Copyright feat. Mr. V & Miss Patty",
        title: "In Da Club (Shake Sh-T Up) (Feat. Mr. V & Miss Patty) (Copyright Main Mix)",
        correct_title: "In Da Club (Shake Sh-T Up) (Copyright Main Mix)",
    },
    FormattingTestData {
        artist: "The Weeknd",
        correct_artist: "The Weeknd feat. Ariana Grande",
        title: "Save Your Tears feat Ariana Grande (Flipout Purple Disco Machine Edit)",
        correct_title: "Save Your Tears (Flipout Purple Disco Machine Edit)",
    },
    FormattingTestData {
        artist: "The Weeknd",
        correct_artist: "The Weeknd feat. Ariana Grande",
        title: "Save Your Tears feat Ariana Grande - Flipout Purple Disco Machine Edit",
        correct_title: "Save Your Tears (Flipout Purple Disco Machine Edit)",
    },
    FormattingTestData {
        artist: "Madonna Feat. Kanye West",
        correct_artist: "Madonna feat. Kanye West",
        title: "Beat Goes On (feat. Kanye West) (Featuring Kanye West Album Version)",
        correct_title: "Beat Goes On (Album Version)",
    },
    FormattingTestData {
        artist: "Daft Punk & Pharrell Williams",
        correct_artist: "Daft Punk feat. Pharrell Williams",
        title: "Get Lucky feat. Pharrell",
        correct_title: "Get Lucky",
    },
    FormattingTestData {
        artist: "Earth, Wind & Fire",
        correct_artist: "Earth, Wind & Fire feat. A, B & C",
        title: "Song feat. A, B, & C",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Aa ",
        correct_artist: "Aa feat. Artist",
        title: "Ft Artist",
        correct_title: "",
    },
    FormattingTestData {
        artist: "Artist feat. A",
        correct_artist: "Artist feat. A & B",
        title: "Song feat. A & B",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist feat. A, B",
        correct_artist: "Artist feat. A, B & C",
        title: "Song (feat. B & C)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song feat. Artist",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Kanye West",
        correct_artist: "Kanye West",
        title: "Song feat. Kanye",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song feat. Artist & Guest",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song ft. Guest",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song featuring Guest",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song (Featuring Guest)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song (ft Guest)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song w/ Guest",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest & Other",
        title: "Song feat. Guest and Other",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest, Other & Third",
        title: "Song feat. Guest, Other and Third",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song (feat. Guest) (Remix)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Guest",
        title: "Song feat. Guest - Remix",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist feat. Other",
        title: "Song (Guest Remix) feat. Other",
        correct_title: "Song (Guest Remix)",
    },
    FormattingTestData {
        artist: "Artist feat.Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist ft Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist Ft. Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist (feat. Guest)",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist feat. - Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist feat.-Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist & Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song feat. Guest",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist, Guest",
        correct_artist: "Artist feat. Guest",
        title: "Song (feat. Guest)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Ann & Annie",
        correct_artist: "Annie feat. Ann",
        title: "Song feat. Ann",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "DJ Snake feat. Lil Jon",
        correct_artist: "DJ Snake feat. Lil Jon",
        title: "Turn Down for What",
        correct_title: "Turn Down for What",
    },
    // A featured name that only starts a word of the artist is a different name
    FormattingTestData {
        artist: "Annie & Bob",
        correct_artist: "Annie & Bob feat. Ann",
        title: "Song feat. Ann",
        correct_title: "Song",
    },
    // A featured name that only ends a word of the artist is a different name
    FormattingTestData {
        artist: "Joanne & Bob",
        correct_artist: "Joanne & Bob feat. Anne",
        title: "Song feat. Anne",
        correct_title: "Song",
    },
    // A title that holds only featured artists is left empty when they join the ones the artist already has
    FormattingTestData {
        artist: "DJ Khaled feat. Drake",
        correct_artist: "DJ Khaled feat. Drake & Rick Ross",
        title: "(feat. Rick Ross)",
        correct_title: "",
    },
];

static FORMATTING_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "ASAP Ferg x A-Ha",
        correct_artist: "ASAP Ferg x A-Ha",
        title: "Plain Jane (Nick Bike Edit + Acap In & Out)[Clean]",
        correct_title: "Plain Jane (Nick Bike Edit + Acapella In-Out) (Clean)",
    },
    FormattingTestData {
        artist: "Aazar ft. French Montana",
        correct_artist: "Aazar feat. French Montana",
        title: "The Carnival (Inst)",
        correct_title: "The Carnival (Instrumental)",
    },
    FormattingTestData {
        artist: "Aitch & AJ Tracey ft. Tay Keith",
        correct_artist: "Aitch & AJ Tracey feat. Tay Keith",
        title: "Rain (DJcity Intro - Clean)",
        correct_title: "Rain (Clean Intro)",
    },
    FormattingTestData {
        artist: "GoRilla x Kendrick Lamar",
        correct_artist: "GoRilla x Kendrick Lamar",
        title: "FNF Let's Go (Nick Bike 'Humble' Edit)(Acap In Out)(Clean)",
        correct_title: "FNF Let's Go (Nick Bike 'Humble' Edit) (Acapella In-Out) (Clean)",
    },
    FormattingTestData {
        artist: "Big Sean",
        correct_artist: "Big Sean",
        title: "Dance (A$$) - Tall Boys Remix (DJcity Intro - Dirty)",
        correct_title: "Dance (A$$) (Tall Boys Remix) (Dirty Intro)",
    },
    FormattingTestData {
        artist: "Big Sean W/Taku",
        correct_artist: "Big Sean feat. Taku",
        title: "Dance (A$$)",
        correct_title: "Dance (A$$)",
    },
    FormattingTestData {
        artist: "Beyonce",
        correct_artist: "Beyonce",
        title: "Beyonce - Texas Hold Em (Flipout X KON _I Want To Thank You_ Edit)(Instrumental)",
        correct_title: "Texas Hold Em (Flipout X KON 'I Want To Thank You' Edit) (Instrumental)",
    },
    FormattingTestData {
        artist: "Evelyn 'Champagne' King",
        correct_artist: "Evelyn 'Champagne' King",
        title: "I'm In Love (TRAYZE QUANT REMASTER)",
        correct_title: "I'm In Love (TRAYZE QUANT REMASTER)",
    },
    FormattingTestData {
        artist: "SWV",
        correct_artist: "SWV",
        title: "Youre The One (TRAYZE REMASTER EDIT EXT)",
        correct_title: "You're The One (TRAYZE REMASTER EDIT EXT)",
    },
    FormattingTestData {
        artist: "Giacca & Flores",
        correct_artist: "Giacca & Flores",
        title: "New Monday (Original Mix/Cyberkid Re-Edit)",
        correct_title: "New Monday (Cyberkid Re-Edit)",
    },
    FormattingTestData {
        artist: "Curtis Mayfield",
        correct_artist: "Curtis Mayfield",
        title: "Do Do Wap Is Strong In Here (Ashley Beedle Re-Edit/Beat Junkie Sound Edit)",
        correct_title: "Do Do Wap Is Strong In Here (Ashley Beedle Re-Edit) (Beat Junkie Sound Edit)",
    },
    FormattingTestData {
        artist: "L.B.C. Crew (Feat. - Tray D & South Sentrel)",
        correct_artist: "L.B.C. Crew feat. Tray D & South Sentrel",
        title: "Beware Of My Crew (Dj Pooh Remix Instrumental)",
        correct_title: "Beware Of My Crew (DJ Pooh Remix Instrumental)",
    },
    FormattingTestData {
        artist: "S'hustryi Beats",
        correct_artist: "S'hustryi Beats feat. Theodor",
        title: "Force (feat.Theodor) (Remaster)",
        correct_title: "Force (Remaster)",
    },
    FormattingTestData {
        artist: "Son Of Kick & Paigey Cakey feat.Lady Leshurr",
        correct_artist: "Son Of Kick & Paigey Cakey feat. Lady Leshurr",
        title: "Hours (Marshall F Remix)",
        correct_title: "Hours (Marshall F Remix)",
    },
    FormattingTestData {
        artist: "Nina Sky",
        correct_artist: "Nina Sky",
        title: "Move Ya Body (Trayze Acap-In)",
        correct_title: "Move Ya Body (Trayze Acapella Intro)",
    },
    FormattingTestData {
        artist: "Beyoncé",
        correct_artist: "Beyoncé",
        title: "Break My Soul (Trayze Acap-In Out)",
        correct_title: "Break My Soul (Trayze Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Talib Kweli feat. Anny Dobson & William Taylor & Nina Simone)",
        correct_artist: "Talib Kweli feat. Anny Dobson & William Taylor & Nina Simone",
        title: "Get By (Trayze Resist Acapella In Edit)",
        correct_title: "Get By (Trayze Resist Acapella Intro Edit)",
    },
    FormattingTestData {
        artist: "Drake & 21 Savage",
        correct_artist: "Drake & 21 Savage",
        title: "Pussy & Millions (Nick Bike Acapella In:Out)",
        correct_title: "Pussy & Millions (Nick Bike Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Drake & 21 Savage",
        correct_artist: "Drake & 21 Savage",
        title: "Pussy & Millions (Nick Bike Acap In:Out)",
        correct_title: "Pussy & Millions (Nick Bike Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Tony Touch, Oscar G",
        correct_artist: "Tony Touch, Oscar G",
        title: "Sacude (Oscar G 305 Dub)",
        correct_title: "Sacude (Oscar G 305 Dub)",
    },
    FormattingTestData {
        artist: "The Prodigy",
        correct_artist: "The Prodigy",
        title: "Poison (95 EQ)",
        correct_title: "Poison (95 EQ)",
    },
    FormattingTestData {
        artist: "Erica Banks",
        correct_artist: "Erica Banks",
        title: "Real Rap B**** (Poppin It) (Clean Intro)",
        correct_title: "Real Rap B**** (Poppin It) (Clean Intro)",
    },
    FormattingTestData {
        artist: "Frankie Cutlass",
        correct_artist: "Frankie Cutlass",
        title: "Original Mix 1994",
        correct_title: "Original Mix 1994",
    },
    FormattingTestData {
        artist: "Steve 'Silk' Hurley feat. Sharon Pass",
        correct_artist: "Steve 'Silk' Hurley feat. Sharon Pass",
        title: "The Word Is Love (Silk's Original Mix Of Life)",
        correct_title: "The Word Is Love (Silk's Original Mix Of Life)",
    },
    FormattingTestData {
        artist: "Dr. Dre feat. The Lady Of Rage & The Dogg Pound",
        correct_artist: "Dr. Dre feat. The Lady Of Rage & The Dogg Pound",
        title: "Puffin' On Blunts And Drankin' Tanqueray (12 Version) (Dirty)",
        correct_title: "Puffin' On Blunts And Drankin' Tanqueray (12'' Version) (Dirty)",
    },
    FormattingTestData {
        artist: "Frankie Cutlass",
        correct_artist: "Frankie Cutlass",
        title: "Song Name (Original Mix)",
        correct_title: "Song Name",
    },
    FormattingTestData {
        artist: "Sadat X feat. Grand Puba & Lord Jamar",
        correct_artist: "Sadat X feat. Grand Puba & Lord Jamar",
        title: "Lump Lump (Nubian Remix) (Clean-Beat Junkie Sound Edit)",
        correct_title: "Lump Lump (Nubian Remix) (Clean Beat Junkie Sound Edit)",
    },
    FormattingTestData {
        artist: "Sadat X feat. Grand Puba & Lord Jamar",
        correct_artist: "Sadat X feat. Grand Puba & Lord Jamar",
        title: "Lump Lump  - Nubian Remix) (Dirty-Beat Junkie Sound Edit)",
        correct_title: "Lump Lump (Nubian Remix) (Dirty Beat Junkie Sound Edit)",
    },
    FormattingTestData {
        artist: "Drake Feat. Sza & Sexyy Red",
        correct_artist: "Drake feat. SZA & Sexyy Red",
        title: "Rich Baby Daddy (Constantine Remix)",
        correct_title: "Rich Baby Daddy (Constantine Remix)",
    },
    FormattingTestData {
        artist: "Fake Omarion",
        correct_artist: "Fake Omarion",
        title: "Post2b (Alien Bankroll) Rmx",
        correct_title: "Post2b (Alien Bankroll) (Remix)",
    },
    FormattingTestData {
        artist: "Mr. V ",
        correct_artist: "Mr. V",
        title: "H.O.U.S.E",
        correct_title: "H.O.U.S.E",
    },
    FormattingTestData {
        artist: "Queen Latifah",
        correct_artist: "Queen Latifah",
        title: "u.n.i.t.y",
        correct_title: "U.N.I.T.Y",
    },
    FormattingTestData {
        artist: "Various Artists - AC Soul Symphony",
        correct_artist: "AC Soul Symphony",
        title: "Windy City Theme",
        correct_title: "Windy City Theme",
    },
    FormattingTestData {
        artist: "Various Artists",
        correct_artist: "AC Soul Symphony",
        title: "AC Soul Symphony - Windy City Theme",
        correct_title: "Windy City Theme",
    },
    FormattingTestData {
        artist: "Various Artists",
        correct_artist: "Jerzzey Boy",
        title: "Jerzzey Boy – Is It Good To You?",
        correct_title: "Is It Good To You?",
    },
    FormattingTestData {
        artist: "DJ Quik feat. Nate Dogg",
        correct_artist: "DJ Quik feat. Nate Dogg",
        title: "Black Mercedes (Clean)-Mm Intro",
        correct_title: "Black Mercedes (Clean) (Mm Intro)",
    },
    FormattingTestData {
        artist: "Justin Timberlake & *NSYNC",
        correct_artist: "Justin Timberlake & NSYNC",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "(Original Mix)",
        correct_title: "(Original Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "...",
        correct_title: "...",
    },
    FormattingTestData {
        artist: "Little Feat",
        correct_artist: "Little Feat",
        title: "Dixie Chicken",
        correct_title: "Dixie Chicken",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "7 In The Morning",
        correct_title: "7 In The Morning",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "12 In A Row",
        correct_title: "12 In A Row",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song 12 In",
        correct_title: "Song 12''",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (7 In Mix)",
        correct_title: "Song (7'' Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song w/o Drums",
        correct_title: "Song w/o Drums",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (DJCity.com)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song [djcity.com]",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Kraftwerk",
        correct_artist: "Kraftwerk",
        title: "Tief Im Westen",
        correct_title: "Tief Im Westen",
    },
    FormattingTestData {
        artist: "Ofra Haza",
        correct_artist: "Ofra Haza",
        title: "Im Nin'alu",
        correct_title: "Im Nin'alu",
    },
    FormattingTestData {
        artist: "Henry Valentino",
        correct_artist: "Henry Valentino",
        title: "Im Wagen Vor Mir",
        correct_title: "Im Wagen Vor Mir",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Dirty!)",
        correct_title: "Song (Dirty)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song Dirty!",
        correct_title: "Song Dirty",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Live), Pt. 2",
        correct_title: "Song (Live) (Pt. 2)",
    },
    FormattingTestData {
        artist: "DAFT PUNK FEAT. PHARRELL",
        correct_artist: "Daft Punk feat. Pharrell",
        title: "GET LUCKY RADIO EDIT",
        correct_title: "Get Lucky Radio Edit",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "DJ DJ DJ DJ DJ",
        correct_title: "DJ DJ DJ DJ DJ",
    },
    FormattingTestData {
        artist: "Mo¨tley Cru¨e",
        correct_artist: "Mötley Crüe",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Beyonce¨",
        correct_artist: "Beyoncë",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Ma¨dchen U¨ber Alles",
        correct_title: "Mädchen Über Alles",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Nai¨ve O¨l",
        correct_title: "Naïve Öl",
    },
    FormattingTestData {
        artist: "Artist - ",
        correct_artist: "Artist",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: " - Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist - -",
        correct_artist: "Artist",
        title: "- - Song -",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song -",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "-",
        correct_artist: "",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Jay-Z",
        correct_artist: "Jay-Z",
        title: "-Isms - Remix",
        correct_title: "-Isms (Remix)",
    },
    FormattingTestData {
        artist: "Jay-Z",
        correct_artist: "Jay-Z",
        title: "99 Problems",
        correct_title: "99 Problems",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song.mp3",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song.aif.mp3",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song.flac",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist.aiff",
        correct_artist: "Artist",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song´s",
        correct_title: "Song's",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song`s",
        correct_title: "Song's",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song – Remix",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song — Remix",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song...",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Wait... What",
        correct_title: "Wait What",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song.. Remix",
        correct_title: "Song Remix",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Original Mix/Edit)",
        correct_title: "Song (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (12\" Mix)",
        correct_title: "Song (12'' Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (12 Version) Edit",
        correct_title: "Song (12'' Version) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Inst)",
        correct_title: "Song (Instrumental)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song W/Drums",
        correct_title: "Song With Drums",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Clean-Edit)",
        correct_title: "Song (Clean Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Dirty-Edit)",
        correct_title: "Song (Dirty Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Intro - Clean)",
        correct_title: "Song (Clean Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Intro - Dirty)",
        correct_title: "Song (Dirty Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Clean - Intro)",
        correct_title: "Song (Clean Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Dirty - Intro)",
        correct_title: "Song (Dirty Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Dirty)",
        correct_title: "Song (Dirty)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Clean)",
        correct_title: "Song (Clean)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Dirty Dancing",
        correct_title: "Dirty Dancing",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song!!!",
        correct_title: "Song!",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song _Remix_ Edit",
        correct_title: "Song 'Remix' Edit",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (12 Inch Mix)",
        correct_title: "Song (12'' Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (12Inch)",
        correct_title: "Song (12'')",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (7 Inch Edit)",
        correct_title: "Song (7'' Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (7inch)",
        correct_title: "Song (7'')",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (12in Version)",
        correct_title: "Song (12'' Version)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (7in Vinyl)",
        correct_title: "Song (7'' Vinyl)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song 12in - Remix",
        correct_title: "Song 12'' (Remix)",
    },
    FormattingTestData {
        artist: "Artist™",
        correct_artist: "Artist",
        title: "Song®",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Missy Elliot",
        correct_artist: "Missy Elliott",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Missy Elliot & Timbaland",
        correct_artist: "Missy Elliott & Timbaland",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Gangstarr",
        correct_artist: "Gang Starr",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Sza",
        correct_artist: "SZA",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Youre The One",
        correct_title: "You're The One",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "I'm Coming",
        correct_title: "I'm Coming",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Youve Got It",
        correct_title: "You've Got It",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Cant Stop",
        correct_title: "Can't Stop",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Wont Stop",
        correct_title: "Won't Stop",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Dont Stop",
        correct_title: "Don't Stop",
    },
    FormattingTestData {
        artist: "Dj Snake",
        correct_artist: "DJ Snake",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Dj Edit)",
        correct_title: "Song (DJ Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (original mix)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song DJCity",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Intro/Outro)",
        correct_title: "Song (Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Intro & Outro)",
        correct_title: "Song (Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Intro DJ Dynamite Edit)",
        correct_title: "Song (DJ Dynamite Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Aca In)",
        correct_title: "Song (Acapella Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Aca Intro/Aca Outro)",
        correct_title: "Song (Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Aca Out)",
        correct_title: "Song (Acapella Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acap-In)",
        correct_title: "Song (Acapella Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acap - DIY)",
        correct_title: "Song (Acapella DIY)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acap In/Out)",
        correct_title: "Song (Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acap)",
        correct_title: "Song (Acapella)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acapella In/Out)",
        correct_title: "Song (Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acapella In)",
        correct_title: "Song (Acapella Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acapella Intro/Out)",
        correct_title: "Song (Acapella In-Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acapella-Intro)",
        correct_title: "Song (Acapella Intro)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Acapella-Out)",
        correct_title: "Song (Acapella Out)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Artist - Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Various Artists",
        correct_artist: "Artist",
        title: "Artist - Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Various Artists",
        correct_artist: "",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Various Artists - Artist",
        correct_artist: "Artist",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "ARTIST NAME",
        correct_artist: "Artist Name",
        title: "THIS IS A LOUD TITLE",
        correct_title: "This Is a Loud Title",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "LOUD TITLE",
        correct_title: "LOUD TITLE",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "a.b.c.d",
        correct_title: "A.B.C.D",
    },
    FormattingTestData {
        artist: "artist",
        correct_artist: "artist",
        title: "song",
        correct_title: "song",
    },
];

static NESTED_PARENTHESES_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Janet Jackson",
        correct_artist: "Janet Jackson",
        title: "This is a test (with some (nested) parentheses (and (some) more))",
        correct_title: "This is a test (with some) (nested parentheses) (and) (some more)",
    },
    FormattingTestData {
        artist: "Krewella",
        correct_artist: "Krewella",
        title: "Live For The Night (Simo 128 (70) (Trayze Rmx) Transition) (Quick)",
        correct_title: "Live For The Night (Simo 128) (70) (Trayze Remix Transition) (Quick)",
    },
    FormattingTestData {
        artist: "Krewella",
        correct_artist: "Krewella",
        title: "Live For The Night ((Trayze Remix) Transition (Quick))",
        correct_title: "Live For The Night (Trayze Remix Transition) (Quick)",
    },
];

static DUPLICATE_PARENTHESES_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Gunchback Boogie Band, The",
        correct_artist: "The Gunchback Boogie Band",
        title: "Funn ()))",
        correct_title: "Funn",
    },
    FormattingTestData {
        artist: "DJ Test",
        correct_artist: "DJ Test",
        title: "Song ((Remix))",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "DJ Test",
        correct_artist: "DJ Test",
        title: "Song ( (Remix) )",
        correct_title: "Song (Remix)",
    },
];

static PARENTHESES_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Redbone",
        correct_artist: "Redbone",
        title: "Come And Get Your Love (Nick Bike Extended Mix) (Instrumental) 2.2",
        correct_title: "Come And Get Your Love (Nick Bike Extended Mix) (Instrumental) (2.2)",
    },
    FormattingTestData {
        artist: "Patrick Adams",
        correct_artist: "Patrick Adams",
        title: "I'm A Big Freak (R U 1 2) Alkalino re-edit",
        correct_title: "I'm A Big Freak (R U 1 2) (Alkalino re-edit)",
    },
    FormattingTestData {
        artist: "Sylvester",
        correct_artist: "Sylvester",
        title: "You Make Me Feel (Mighty Real) (Clean)",
        correct_title: "You Make Me Feel (Mighty Real) (Clean)",
    },
    FormattingTestData {
        artist: "Cover Artist",
        correct_artist: "Cover Artist",
        title: "You Make Me Feel (Mighty Real) Clean",
        correct_title: "You Make Me Feel (Mighty Real) (Clean)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "(You Make Me Feel) Mighty Real",
        correct_title: "(You Make Me Feel) Mighty Real",
    },
    FormattingTestData {
        artist: "The Bucketheads",
        correct_artist: "The Bucketheads",
        title: "The Bomb (These Sounds Fall Into My Mind) - KARYO, LPACA & James August Remix",
        correct_title: "The Bomb (These Sounds Fall Into My Mind) (KARYO, LPACA & James August Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Radio Edit) - (Clean)",
        correct_title: "Song (Radio Edit) (Clean)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song [Remix]",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song {Extended Mix}",
        correct_title: "Song (Extended Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song [[Remix]]",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song{Remix}Edit",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song(Remix)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix)Edit",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix)(Edit)",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix)-Edit",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix) - (Edit)",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song - (Remix)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (- Remix)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song ( - Remix)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix -)",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song ( Remix )",
        correct_title: "Song (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song ()",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song( )",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song - Extended Mix",
        correct_title: "Song (Extended Mix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song - Remix - Edit",
        correct_title: "Song (Remix) (Edit)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Remix) Edit (Clean)",
        correct_title: "Song (Remix) (Edit) (Clean)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Guest - Remix)",
        correct_title: "Song (Guest) (Remix)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (Live), Pt. 1",
        correct_title: "Song (Live) (Pt. 1)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song, Pt. 2",
        correct_title: "Song, Pt. 2",
    },
    // A multibyte character right after a closing parenthesis
    FormattingTestData {
        artist: "Björk",
        correct_artist: "Björk",
        title: "Jóga (Remix)Édition",
        correct_title: "Jóga (Remix) (Édition)",
    },
];

static REMIX_FORMATTING_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "ACA",
        correct_artist: "ACA",
        title: "Azn Danza - Myles Club Edit",
        correct_title: "Azn Danza (Myles Club Edit)",
    },
    FormattingTestData {
        artist: "Lizzo",
        correct_artist: "Lizzo",
        title: "About Damn Time - Purple Disco Machine (Dirty Intro)",
        correct_title: "About Damn Time (Purple Disco Machine) (Dirty Intro)",
    },
    FormattingTestData {
        artist: "Lizzo",
        correct_artist: "Lizzo",
        title: "About Damn Time (Remix) - Purple Disco Machine (Dirty Intro)",
        correct_title: "About Damn Time (Remix) (Purple Disco Machine) (Dirty Intro)",
    },
];

static REMOVE_BPM_AND_KEY_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Toosii",
        correct_artist: "Toosii",
        title: "Favorite Song (Trayze My Boo Edit) 130 11a",
        correct_title: "Favorite Song (Trayze My Boo Edit)",
    },
    FormattingTestData {
        artist: "Tori Kelly",
        correct_artist: "Tori Kelly",
        title: "Cut (Trayze Acap Out) 136",
        correct_title: "Cut (Trayze Acapella Out)",
    },
    FormattingTestData {
        artist: "Stevie Wonder",
        correct_artist: "Stevie Wonder",
        title: "Signed, Sealed, Delivered - Trayze Nola Bounce Flip - 102 4a",
        correct_title: "Signed, Sealed, Delivered (Trayze Nola Bounce Flip)",
    },
    FormattingTestData {
        artist: "Rihanna",
        correct_artist: "Rihanna",
        title: "Right Now (Facetyme Remix) (132 Ebm)",
        correct_title: "Right Now (Facetyme Remix)",
    },
    FormattingTestData {
        artist: "Rihanna",
        correct_artist: "Rihanna",
        title: "Lift Me Up (Trayze Drop Leaf Edit) (89 11b)",
        correct_title: "Lift Me Up (Trayze Drop Leaf Edit)",
    },
    FormattingTestData {
        artist: "Rihanna",
        correct_artist: "Rihanna",
        title: "Lift Me Up (Trayze Drop Leaf Edit) (89 11b)",
        correct_title: "Lift Me Up (Trayze Drop Leaf Edit)",
    },
    FormattingTestData {
        artist: "Don Omar feat. Lucenzo",
        correct_artist: "Don Omar feat. Lucenzo",
        title: "Danza Kuduro (Trayze Acapella In Out Edit) (130 8b)",
        correct_title: "Danza Kuduro (Trayze Acapella In-Out Edit)",
    },
    FormattingTestData {
        artist: "Libianca feat. Ayra Starr & Omah Lay",
        correct_artist: "Libianca feat. Ayra Starr & Omah Lay",
        title: "People (Trayze Remix) (113 4b)",
        correct_title: "People (Trayze Remix)",
    },
    FormattingTestData {
        artist: "Donna Summer",
        correct_artist: "Donna Summer",
        title: "Hot Stuff [The Reflex Revision] 120bpm",
        correct_title: "Hot Stuff (The Reflex Revision)",
    },
    FormattingTestData {
        artist: "The Jam",
        correct_artist: "The Jam",
        title: "Town Called Malice [The Reflex Revision] 102bpm ",
        correct_title: "Town Called Malice (The Reflex Revision)",
    },
    FormattingTestData {
        artist: "The Jam",
        correct_artist: "The Jam",
        title: "Town Called Malice [The Reflex Revision] 2023 Update 102bpm ",
        correct_title: "Town Called Malice (The Reflex Revision) (2023 Update)",
    },
    FormattingTestData {
        artist: "Ivy Lab",
        correct_artist: "Ivy Lab",
        title: "650 CC",
        correct_title: "650 CC",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Hot 97 FM",
        correct_title: "Hot 97 FM",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Top 100 DJs",
        correct_title: "Top 100 DJs",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Poison (95 EQ)",
        correct_title: "Poison (95 EQ)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Section 80 EP",
        correct_title: "Section 80 EP",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Route 66 VIP",
        correct_title: "Route 66 VIP",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (99 VIP)",
        correct_title: "Song (99 VIP)",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (124 F#m)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song 124 8A",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (124 BPM)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (128)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song (128 8A)",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song 128bpm",
        correct_title: "Song",
    },
];

static WHITESPACE_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "That Chick Angel, Casa Di & Steve Terrell\n",
        correct_artist: "That Chick Angel, Casa Di & Steve Terrell",
        title: "One Margarita\t(Margarita Song) (Clean)",
        correct_title: "One Margarita (Margarita Song) (Clean)",
    },
    FormattingTestData {
        artist: " That Chick Angel,  Steve Terrell   ",
        correct_artist: "That Chick Angel, Steve Terrell",
        title: "One      \t\tMargarita(Margarita Song )( Clean)",
        correct_title: "One Margarita (Margarita Song) (Clean)",
    },
    FormattingTestData {
        artist: "A.D.  ",
        correct_artist: "A.D.",
        title: " Through the Shuffle ",
        correct_title: "Through the Shuffle",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song  Remix",
        correct_title: "Song Remix",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song\tRemix",
        correct_title: "Song Remix",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song , Part",
        correct_title: "Song, Part",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song�Remix",
        correct_title: "Song Remix",
    },
];

static TRAILING_ARTICLE_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Temptations, The",
        correct_artist: "The Temptations",
        title: "Treat Her Like a Lady (Remaster)",
        correct_title: "Treat Her Like a Lady (Remaster)",
    },
    FormattingTestData {
        artist: "Beatles, The",
        correct_artist: "The Beatles",
        title: "Hey Jude",
        correct_title: "Hey Jude",
    },
    FormattingTestData {
        artist: "Rolling Stones, the",
        correct_artist: "The Rolling Stones",
        title: "Paint It Black",
        correct_title: "Paint It Black",
    },
    FormattingTestData {
        artist: "The Temptations",
        correct_artist: "The Temptations",
        title: "My Girl",
        correct_title: "My Girl",
    },
];

static URL_CASING_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "Www.example.Com",
        correct_artist: "www.example.com",
        title: "Some Title",
        correct_title: "Some Title",
    },
    FormattingTestData {
        artist: "DJ Test",
        correct_artist: "DJ Test",
        title: "Track (WWW.EXAMPLE.COM)",
        correct_title: "Track (www.EXAMPLE.com)",
    },
    FormattingTestData {
        artist: "WWW.SoundCloud.COM",
        correct_artist: "www.SoundCloud.com",
        title: "My Song",
        correct_title: "My Song",
    },
    FormattingTestData {
        artist: "www.example.com",
        correct_artist: "www.example.com",
        title: "Already Lowercase",
        correct_title: "Already Lowercase",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Visit Www.Site.Com",
        correct_title: "Visit www.Site.com",
    },
];

static FILE_FORMATTING_TEST_DATA: &[FormattingTestData] = &[
    FormattingTestData {
        artist: "A*rtist",
        correct_artist: "A-rtist",
        title: "Na<me",
        correct_title: "Na-me",
    },
    FormattingTestData {
        artist: "Artist with  Spaces",
        correct_artist: "Artist with Spaces",
        title: "Title  with   Spaces",
        correct_title: "Title with Spaces",
    },
    FormattingTestData {
        artist: "Artist \"Name\"",
        correct_artist: "Artist ''Name''",
        title: "Title \"Version\"",
        correct_title: "Title ''Version''",
    },
    FormattingTestData {
        artist: "A/rtist|Name",
        correct_artist: "A-rtist-Name",
        title: "T:itle*Name?",
        correct_title: "T-itle-Name-",
    },
    FormattingTestData {
        artist: "Artist-Name",
        correct_artist: "Artist-Name",
        title: "Title (Original Mix)",
        correct_title: "Title (Original Mix)",
    },
    FormattingTestData {
        artist: "Artist/Name",
        correct_artist: "Artist-Name",
        title: "Title/Name (VIP Remix)",
        correct_title: "Title-Name (VIP Remix)",
    },
    FormattingTestData {
        artist: "Mary J Blige",
        correct_artist: "Mary J Blige",
        title: "Love No Limit (Flipout Acoustic Mix W/Drums)",
        correct_title: "Love No Limit (Flipout Acoustic Mix W-Drums)",
    },
    FormattingTestData {
        artist: "Erica Banks",
        correct_artist: "Erica Banks",
        title: "Real Rap B**** (Poppin It) (Clean Intro)",
        correct_title: "Real Rap B---- (Poppin It) (Clean Intro)",
    },
    FormattingTestData {
        artist: "AC/DC",
        correct_artist: "AC-DC",
        title: "Back In Black",
        correct_title: "Back In Black",
    },
    FormattingTestData {
        artist: "Artist\\Other",
        correct_artist: "Artist-Other",
        title: "Song",
        correct_title: "Song",
    },
    FormattingTestData {
        artist: "Artist",
        correct_artist: "Artist",
        title: "Song | Edit",
        correct_title: "Song - Edit",
    },
];

/// Every tag formatting case, for the checks that apply to all of them.
/// Albums with the expected formatted album.
static ALBUM_TEST_DATA: &[TextTestData] = &[
    TextTestData {
        input: "  Album  ",
        correct: "Album",
    },
    TextTestData {
        input: "Album (Deluxe Edition)",
        correct: "Album (Deluxe Edition)",
    },
    TextTestData {
        input: "Album (Deluxe))",
        correct: "Album (Deluxe)",
    },
    TextTestData {
        input: "Album ((Deluxe)",
        correct: "Album (Deluxe)",
    },
    TextTestData {
        input: "Album (Edit (Remix))",
        correct: "Album (Edit (Remix))",
    },
    TextTestData {
        input: "Album ()",
        correct: "Album",
    },
    TextTestData {
        input: "Album – Remastered",
        correct: "Album - Remastered",
    },
    // Albums keep square and curly brackets, unlike artists and titles
    TextTestData {
        input: "Album [Deluxe Edition]",
        correct: "Album [Deluxe Edition]",
    },
    TextTestData {
        input: "www.site.com",
        correct: "site.com",
    },
];

/// Genres with the expected formatted genre.
static GENRE_TEST_DATA: &[TextTestData] = &[
    TextTestData {
        input: "Rock",
        correct: "Rock",
    },
    TextTestData {
        input: "A",
        correct: "",
    },
    TextTestData {
        input: "Hip Hop",
        correct: "Hip-Hop",
    },
    TextTestData {
        input: "R'n'B",
        correct: "R&B",
    },
    TextTestData {
        input: "90's",
        correct: "90s",
    },
    TextTestData {
        input: "Tech House",
        correct: "House Tech",
    },
    TextTestData {
        input: "Electronic / Dance",
        correct: "Electronic, Dance",
    },
    TextTestData {
        input: "Original Samples / Funk",
        correct: "Funk",
    },
    TextTestData {
        input: "Pop,,Rock",
        correct: "Pop, Rock",
    },
    TextTestData {
        input: "Pop / Pop",
        correct: "Pop",
    },
    TextTestData {
        input: "Pop, Rock, pop",
        correct: "Pop, Rock",
    },
    TextTestData {
        input: "Funk ())",
        correct: "Funk",
    },
    TextTestData {
        input: "Funk (Soul))",
        correct: "Funk (Soul)",
    },
    TextTestData {
        input: "90s R&B",
        correct: "R&B 90s",
    },
    TextTestData {
        input: "1990s Hip-Hop",
        correct: "Hip-Hop 90s",
    },
    TextTestData {
        input: "2010s Pop",
        correct: "Pop 2010s",
    },
    TextTestData {
        input: "Classic X 80s",
        correct: "80s",
    },
    TextTestData {
        input: "Classics X 80s",
        correct: "80s",
    },
    TextTestData {
        input: "Dub Techno",
        correct: "Techno Dub",
    },
    TextTestData {
        input: "West Coast Rap",
        correct: "Hip-Hop West Coast",
    },
    TextTestData {
        input: "Nu Disco",
        correct: "Disco Nu",
    },
    TextTestData {
        input: "Indie Hip-Hop",
        correct: "Hip-Hop Indie",
    },
    TextTestData {
        input: "Hip-Hop X R&B",
        correct: "Hip-Hop R&B",
    },
    TextTestData {
        input: "Hip-Hop 24",
        correct: "Hip-Hop 2024",
    },
    TextTestData {
        input: "Hip-Hop 90, West Coast",
        correct: "Hip-Hop 90s, West Coast",
    },
    TextTestData {
        input: "Funk afrobeat",
        correct: "Funk Afrobeat",
    },
    TextTestData {
        input: "R&B R&B",
        correct: "R&B",
    },
    TextTestData {
        input: "Soul X Boogie X Jazz",
        correct: "Soul, Boogie, Jazz",
    },
    TextTestData {
        input: "House, Eurodance",
        correct: "Eurodance",
    },
    TextTestData {
        input: "Euro-House",
        correct: "Eurodance",
    },
    TextTestData {
        input: "Dance, Euro",
        correct: "Eurodance",
    },
];

/// File names without the extension with the artist and title read from them.
static FILENAME_TAGS_TEST_DATA: &[FilenameTagsTestData] = &[
    FilenameTagsTestData {
        filename: "Artist - Song",
        tags: Some(("Artist", "Song")),
    },
    FilenameTagsTestData {
        filename: "Artist  - Song ",
        tags: Some(("Artist", "Song")),
    },
    FilenameTagsTestData {
        filename: "Artist - Song - Remix",
        tags: Some(("Artist", "Song - Remix")),
    },
    FilenameTagsTestData {
        filename: "Song",
        tags: Some(("", "Song")),
    },
    FilenameTagsTestData {
        filename: "",
        tags: None,
    },
    FilenameTagsTestData {
        filename: "Various Artists - Artist - Song",
        tags: Some(("Artist", "Song")),
    },
    FilenameTagsTestData {
        filename: "Various Artists - Song",
        tags: Some(("", "Song")),
    },
];

const ALL_TAG_TEST_DATA: [&[FormattingTestData]; 11] = [
    BALANCE_PARENTHESES_TEST_DATA,
    FEAT_TEST_DATA,
    FORMATTING_TEST_DATA,
    NESTED_PARENTHESES_TEST_DATA,
    PARENTHESES_TEST_DATA,
    REMIX_FORMATTING_TEST_DATA,
    REMOVE_BPM_AND_KEY_TEST_DATA,
    WHITESPACE_TEST_DATA,
    URL_CASING_TEST_DATA,
    DUPLICATE_PARENTHESES_TEST_DATA,
    TRAILING_ARTICLE_TEST_DATA,
];

/// Input artist and title with the expected formatted results.
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq)]
struct FormattingTestData {
    artist: &'static str,
    correct_artist: &'static str,
    title: &'static str,
    correct_title: &'static str,
}

/// Input text with the expected formatted text.
struct TextTestData {
    input: &'static str,
    correct: &'static str,
}

/// File name with the artist and title expected from it.
struct FilenameTagsTestData {
    filename: &'static str,
    tags: Option<(&'static str, &'static str)>,
}

/// Format each test case and assert that every result matches the expected artist and title,
/// listing all the cases that do not.
fn run_tag_formatting_tests(test_data: &[FormattingTestData]) {
    let failures: Vec<String> = test_data
        .iter()
        .filter_map(|data| {
            let (formatted_artist, formatted_title) =
                formatting::format_tags_for_artist_and_title(data.artist, data.title);
            (formatted_artist != data.correct_artist || formatted_title != data.correct_title).then(|| {
                format!(
                    "{:?} - {:?}\n  formatted: {:?} - {:?}\n  expected:  {:?} - {:?}",
                    data.artist, data.title, formatted_artist, formatted_title, data.correct_artist, data.correct_title
                )
            })
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Format each text and assert that every result matches the expected text, listing all the cases that do not.
fn run_text_formatting_tests(test_data: &[TextTestData], format: impl Fn(&str) -> String) {
    let failures: Vec<String> = test_data
        .iter()
        .filter_map(|data| {
            let formatted = format(data.input);
            (formatted != data.correct)
                .then(|| format!("{:?} gave {formatted:?}, expected {:?}", data.input, data.correct))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn test_balance_parentheses() {
    run_tag_formatting_tests(BALANCE_PARENTHESES_TEST_DATA);
}

#[test]
fn test_feat_formatting() {
    run_tag_formatting_tests(FEAT_TEST_DATA);
}

#[test]
fn test_formatting() {
    run_tag_formatting_tests(FORMATTING_TEST_DATA);
}

#[test]
fn test_nested_parentheses() {
    run_tag_formatting_tests(NESTED_PARENTHESES_TEST_DATA);
}

#[test]
fn test_parentheses() {
    run_tag_formatting_tests(PARENTHESES_TEST_DATA);
}

#[test]
fn test_remix_formatting() {
    run_tag_formatting_tests(REMIX_FORMATTING_TEST_DATA);
}

#[test]
fn test_remove_bpm_and_key() {
    run_tag_formatting_tests(REMOVE_BPM_AND_KEY_TEST_DATA);
}

#[test]
fn test_whitespace_formatting() {
    run_tag_formatting_tests(WHITESPACE_TEST_DATA);
}

#[test]
fn test_url_casing() {
    run_tag_formatting_tests(URL_CASING_TEST_DATA);
}

#[test]
fn test_duplicate_parentheses() {
    run_tag_formatting_tests(DUPLICATE_PARENTHESES_TEST_DATA);
}

#[test]
fn test_trailing_article() {
    run_tag_formatting_tests(TRAILING_ARTICLE_TEST_DATA);
}

#[test]
fn test_filename_formatting() {
    for data in FILE_FORMATTING_TEST_DATA {
        let (formatted_artist, formatted_title) = formatting::format_filename(data.artist, data.title);
        assert_eq!(formatted_artist, data.correct_artist);
        assert_eq!(formatted_title, data.correct_title);
    }
}

#[test]
fn one_formatting_pass_gives_the_final_result() {
    let unstable: Vec<String> = ALL_TAG_TEST_DATA
        .iter()
        .flat_map(|test_data| test_data.iter())
        .filter_map(|data| {
            let single = formatting::format_tags_single_pass(data.artist, data.title);
            (single.0 != data.correct_artist || single.1 != data.correct_title).then(|| {
                format!(
                    "{:?} - {:?}\n  one pass: {:?} - {:?}\n  expected: {:?} - {:?}",
                    data.artist, data.title, single.0, single.1, data.correct_artist, data.correct_title
                )
            })
        })
        .collect();
    assert!(
        unstable.is_empty(),
        "{} cases need more than one pass:\n{}",
        unstable.len(),
        unstable.join("\n")
    );
}

#[test]
fn test_album_formatting() {
    run_text_formatting_tests(ALBUM_TEST_DATA, formatting::format_album);
}

#[test]
fn album_formatting_is_stable() {
    run_text_formatting_tests(ALBUM_TEST_DATA, |album| {
        formatting::format_album(&formatting::format_album(album))
    });
}

#[test]
fn test_genre_formatting() {
    run_text_formatting_tests(GENRE_TEST_DATA, genre::format_genre);
}

#[test]
fn genre_formatting_is_stable() {
    run_text_formatting_tests(GENRE_TEST_DATA, |text| genre::format_genre(&genre::format_genre(text)));
}

#[test]
fn test_tags_from_filename() {
    for data in FILENAME_TAGS_TEST_DATA {
        let expected = data.tags.map(|(artist, title)| (artist.to_string(), title.to_string()));
        assert_eq!(
            utils::get_tags_from_filename(data.filename),
            expected,
            "{:?}",
            data.filename
        );
    }
}

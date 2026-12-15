//! GSM default alphabet and Turkish national shift tables (3GPP TS 23.038).
pub const GSM7:&str="@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞ\x1bÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";
pub const TURKISH_LOCKING:&str="@£$¥€éùıòÇ\nĞğ\rÅåΔ_ΦΓΛΩΠΨΣΘΞ\x1bŞşßÉ !\"#¤%&'()*+,-./0123456789:;<=>?İABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§çabcdefghijklmnopqrstuvwxyzäöñüà";
pub const GSM7_EXT: &[(u8, char)] = &[
    (10, '\x0c'),
    (20, '^'),
    (40, '{'),
    (41, '}'),
    (47, '\\'),
    (60, '['),
    (61, '~'),
    (62, ']'),
    (64, '|'),
    (101, '€'),
];
pub const TURKISH_SINGLE: &[(u8, char)] = &[
    (10, '\x0c'),
    (20, '^'),
    (40, '{'),
    (41, '}'),
    (47, '\\'),
    (60, '['),
    (61, '~'),
    (62, ']'),
    (64, '|'),
    (101, '€'),
    (71, 'Ğ'),
    (73, 'İ'),
    (83, 'Ş'),
    (99, 'ç'),
    (103, 'ğ'),
    (105, 'ı'),
    (115, 'ş'),
];

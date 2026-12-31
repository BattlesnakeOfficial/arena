-- Add the remaining player-requested language tags (issue #297).
INSERT INTO tags (name, category)
VALUES
    ('Bash', 'language'),
    ('C', 'language'),
    ('Crystal', 'language'),
    ('Haskell', 'language'),
    ('Julia', 'language'),
    ('Lua', 'language'),
    ('Nim', 'language'),
    ('PHP', 'language'),
    ('Scala', 'language'),
    ('Zig', 'language')
ON CONFLICT (name) DO NOTHING;

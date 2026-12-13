-- Add C++ to the curated language tag catalog (requested by a player
-- after migrating from Play).
INSERT INTO tags (name, category)
VALUES ('C++', 'language')
ON CONFLICT (name) DO NOTHING;

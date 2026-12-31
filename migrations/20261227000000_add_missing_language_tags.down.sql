DELETE FROM tags
WHERE category = 'language'
  AND name IN (
      'Bash',
      'C',
      'Crystal',
      'Haskell',
      'Julia',
      'Lua',
      'Nim',
      'PHP',
      'Scala',
      'Zig'
  );

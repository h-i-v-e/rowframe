SELECT id, score, label, active, payload FROM sample WHERE id >= $1 ORDER BY id LIMIT 1024

SELECT id, score, label, active, payload FROM sample WHERE id = ANY($1)

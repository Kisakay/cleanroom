-- Text read in photos (OCR), one row per photo and model; an empty text marks a photo read that shows none.
CREATE TABLE IF NOT EXISTS ocr_text (
    path TEXT NOT NULL, model TEXT NOT NULL, text TEXT NOT NULL, created TEXT NOT NULL, PRIMARY KEY(path, model)
);

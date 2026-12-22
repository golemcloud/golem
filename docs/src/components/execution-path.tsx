import styles from "./execution-path.module.css"

export function ExecutionPath({ steps }: { steps: [string, string][] }) {
  return (
    <ol className={styles.path}>
      {steps.map(([name, action]) => (
        <li key={name}>
          <strong>{name}</strong>
          <span>{action}</span>
        </li>
      ))}
    </ol>
  )
}

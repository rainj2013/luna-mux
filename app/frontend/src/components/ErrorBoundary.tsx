import React from 'react'

interface ErrorBoundaryProps {
  children: React.ReactNode
  fallbackTitle?: string
  retryLabel?: string
  resetKey?: string | number
}

interface ErrorBoundaryState {
  error: Error | null
}

export class ErrorBoundary extends React.Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { error: null }

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error }
  }

  componentDidUpdate(previousProps: ErrorBoundaryProps): void {
    if (this.state.error && previousProps.resetKey !== this.props.resetKey) {
      this.setState({ error: null })
    }
  }

  componentDidCatch(error: Error, info: React.ErrorInfo): void {
    console.error('UI ErrorBoundary caught an error:', error, info.componentStack)
  }

  render(): React.ReactNode {
    if (!this.state.error) return this.props.children
    return (
      <div className="bootstrap-error" role="alert">
        <strong>{this.props.fallbackTitle ?? 'Something went wrong'}</strong>
        <span>{this.state.error.message || String(this.state.error)}</span>
        <button
          type="button"
          className="secondary-button"
          onClick={() => this.setState({ error: null })}
        >
          {this.props.retryLabel ?? 'Retry'}
        </button>
      </div>
    )
  }
}
